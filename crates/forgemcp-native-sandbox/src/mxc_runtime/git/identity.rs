use super::*;

const IDENTITY_ERROR: &str = "Git commit identity is missing or invalid. Configure user.name and user.email in the repository or your global Git config, then retry git_commit.";

pub(super) fn commit_environment(
    config: &RuntimeConfig,
) -> Result<HashMap<String, String>, String> {
    // Let Git interpret the repository config, including author/committer
    // overrides. Global and system config stay disabled in every MXC process.
    let local = run_git(
        config,
        &[
            "config".into(),
            "--no-includes".into(),
            "--null".into(),
            "--get-regexp".into(),
            r"^(user|author|committer)\.(name|email)$".into(),
        ],
        "git config",
        &HashMap::new(),
    )?;
    // --get-regexp exits 1 for no matches.
    if local.truncated
        || !matches!(
            (local.exit_code, local.stdout.is_empty()),
            (Some(0), false) | (Some(1), true)
        )
    {
        return Err("Git repository identity could not be inspected".into());
    }
    resolve(&local.stdout, || global_user(&config.project_root.path))
}

#[derive(Default)]
struct User {
    name: Option<String>,
    email: Option<String>,
}

fn resolve(
    local: &str,
    global: impl FnOnce() -> Option<User>,
) -> Result<HashMap<String, String>, String> {
    let mut fields = HashMap::new();
    for record in local.split_terminator('\0') {
        let (key, value) = record.split_once('\n').ok_or(IDENTITY_ERROR)?;
        fields.insert(key, value);
    }
    let global = std::cell::LazyCell::new(global);
    let mut environment = HashMap::new();
    for (variable, key, default) in [
        ("GIT_AUTHOR_NAME", "author.name", "user.name"),
        ("GIT_AUTHOR_EMAIL", "author.email", "user.email"),
        ("GIT_COMMITTER_NAME", "committer.name", "user.name"),
        ("GIT_COMMITTER_EMAIL", "committer.email", "user.email"),
    ] {
        let value = fields
            .get(key)
            .or_else(|| fields.get(default))
            .copied()
            .or_else(|| {
                let user = global.as_ref()?;
                match default {
                    "user.name" => user.name.as_deref(),
                    _ => user.email.as_deref(),
                }
            })
            .ok_or(IDENTITY_ERROR)?;
        if value.trim().is_empty()
            || value.len() > 1024
            || value.contains(['<', '>', '\u{fffd}'])
            || value.chars().any(char::is_control)
            || (default == "user.email" && value.contains(char::is_whitespace))
        {
            return Err(IDENTITY_ERROR.into());
        }
        environment.insert(variable.into(), value.to_owned());
    }
    Ok(environment)
}

// Only the trusted helper reads these local files. Never grant their paths
// to MXC, follow includes, or copy other settings into scratch or diagnostics.
fn global_user(project: &Path) -> Option<User> {
    let mut user = User::default();
    if let Some(path) = std::env::var_os("GIT_CONFIG_GLOBAL") {
        read_user(Path::new(&path), project, &mut user)?;
    } else {
        let home =
            PathBuf::from(std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?);
        let xdg = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        read_user(&xdg.join("git/config"), project, &mut user)?;
        read_user(&home.join(".gitconfig"), project, &mut user)?;
    }
    Some(user)
}

fn read_user(path: &Path, project: &Path, user: &mut User) -> Option<()> {
    const LIMIT: u64 = 1024 * 1024;
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return None;
    };
    if !matches!(prefix.kind(), std::path::Prefix::Disk(_))
        || !path.is_absolute()
        || is_at_or_below(path, project)
    {
        return None;
    }
    let file = match open_read_no_follow(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(()),
        Err(_) => return None,
    };
    let info = file_inspection(&file).ok()?;
    if !info.is_file
        || info.identity.reparse_point
        || info.identity.links != 1
        || info.bytes > LIMIT
        || comparable(&fs::canonicalize(path).ok()?) != comparable(path)
    {
        return None;
    }
    let mut text = String::new();
    file.take(LIMIT + 1).read_to_string(&mut text).ok()?;
    if text.len() as u64 > LIMIT {
        return None;
    }
    parse_user(&text, user)
}

// Recognize only direct, single-line [user] values. Skip continuations so
// that a line inside an unrelated multiline setting cannot become an identity.
fn parse_user(text: &str, user: &mut User) -> Option<()> {
    let mut in_user = false;
    let mut continued = false;
    let mut quoted = false;
    for line in text.trim_start_matches('\u{feff}').lines() {
        let line = line.trim_start();
        if !continued && line.starts_with('[') {
            in_user = line.split_once(']').is_some_and(|(section, rest)| {
                let rest = rest.trim_start();
                section.eq_ignore_ascii_case("[user")
                    && (rest.is_empty() || rest.starts_with(['#', ';']))
            });
            continue;
        }
        let (key, value) = if continued || line.starts_with(['#', ';']) {
            ("", line)
        } else {
            line.split_once('=').unwrap_or((line, ""))
        };
        let target = match (in_user, key.trim_end().to_ascii_lowercase().as_str()) {
            (true, "name") => Some(&mut user.name),
            (true, "email") => Some(&mut user.email),
            _ => None,
        };
        continued = false;
        let mut chars = value.trim_start().chars();
        let mut result = String::new();
        while let Some(ch) = chars.next() {
            match ch {
                '#' | ';' if !quoted => break,
                '"' => quoted = !quoted,
                '\\' => match chars.next() {
                    None => continued = true,
                    Some(ch @ ('\\' | '"')) => result.push(ch),
                    _ if target.is_none() => (),
                    _ => return None,
                },
                _ if target.is_some() => result.push(ch),
                _ => (),
            }
        }
        if !continued && quoted {
            return None;
        }
        if let Some(target) = target {
            if continued {
                return None;
            }
            *target = Some(result.trim_end().to_owned());
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Option<User> {
        let mut user = User::default();
        parse_user(
            "\u{feff}[User]\r\n name = \"测试 #1\" ; comment\r\n EMAIL = test@example.invalid\n\
             [include]\n path = ignored\n[credential]\n helper = secret\n\
             [user \"other\"]\n name = ignored\n",
            &mut user,
        )?;
        Some(user)
    }

    #[test]
    fn global_files_overlay_by_field_and_reject_project_and_oversized_files() {
        let path =
            std::env::temp_dir().join(format!("forge-identity-{}.config", std::process::id()));
        let project = path.with_extension("project");
        let mut file = File::create_new(&path).unwrap();
        file.write_all(b"[user]\nname = First\nemail = first@example.invalid\n")
            .unwrap();
        drop(file);
        let mut user = User::default();
        read_user(&path, &project, &mut user).unwrap();
        fs::write(
            &path,
            "[user]\nname = Second\n# comment \\\n[other]\nemail = ignored\n",
        )
        .unwrap();
        read_user(&path, &project, &mut user).unwrap();
        assert_eq!(user.name.as_deref(), Some("Second"));
        assert_eq!(user.email.as_deref(), Some("first@example.invalid"));
        assert!(read_user(&path, path.parent().unwrap(), &mut user).is_none());
        File::create(&path)
            .unwrap()
            .set_len(1024 * 1024 + 1)
            .unwrap();
        assert!(read_user(&path, &project, &mut user).is_none());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn missing_local_identity_uses_only_direct_global_user_fields() {
        let env = resolve("", fixture).unwrap();
        assert_eq!(env.len(), 4);
        for role in ["AUTHOR", "COMMITTER"] {
            assert_eq!(env[&format!("GIT_{role}_NAME")], "测试 #1");
            assert_eq!(env[&format!("GIT_{role}_EMAIL")], "test@example.invalid");
        }
    }

    #[test]
    fn complete_repository_identity_never_reads_host_config() {
        let env = resolve(
            "user.name\nOld\0user.name\nLocal\0user.email\nlocal@example.invalid\0\
             author.name\nAuthor\0committer.email\ncommit@example.invalid\0",
            || panic!("unexpected global read"),
        )
        .unwrap();
        assert_eq!(env["GIT_AUTHOR_NAME"], "Author");
        assert_eq!(env["GIT_AUTHOR_EMAIL"], "local@example.invalid");
        assert_eq!(env["GIT_COMMITTER_NAME"], "Local");
        assert_eq!(env["GIT_COMMITTER_EMAIL"], "commit@example.invalid");
    }

    #[test]
    fn partial_identity_fills_only_missing_fields_and_rejects_invalid_values() {
        let env = resolve("user.name\nLocal\0", fixture).unwrap();
        assert_eq!(env["GIT_AUTHOR_NAME"], "Local");
        assert_eq!(env["GIT_COMMITTER_EMAIL"], "test@example.invalid");
        assert_eq!(resolve("", || None).unwrap_err(), IDENTITY_ERROR);
        for local in [
            "user.name\n  \0",
            "user.email\n\0",
            "user.name\nprivate\nextra\0",
            "author.email\n<a@example.invalid>\0",
            "committer.name\nbad\rname\0",
        ] {
            assert_eq!(resolve(local, fixture).unwrap_err(), IDENTITY_ERROR);
        }
    }

    #[test]
    fn global_values_are_bounded_and_never_sourced_from_includes_or_multiline_settings() {
        let mut user = User::default();
        parse_user(
            "[includeIf \"gitdir:*\"]\npath = ignored\n[alias]\nx = one\\\n[user]\nname = ignored\n",
            &mut user,
        ).unwrap();
        assert!(user.name.is_none());
        assert!(parse_user("[user]\nname = \"unterminated", &mut user).is_none());
        assert!(parse_user("[user]\nname = a\\nb", &mut user).is_none());
        assert!(parse_user("[user]\nname = a\\\nb", &mut user).is_none());
        assert!(resolve("", || {
            let mut user = fixture()?;
            user.email = Some("e".repeat(1025));
            Some(user)
        })
        .is_err());
    }
}
