#[cfg(unix)]
use crate::current_user_id;
use crate::{file_identity, open_read_no_follow};
use anyhow::{Result, bail};
use std::fs::Metadata;
use std::io::Read;
use std::path::{Path, PathBuf};

const MINIMUM_TOKEN_BYTES: usize = 32;
const MAXIMUM_TOKEN_BYTES: usize = 4 * 1024;

pub fn read_private_token_file(
    path: &Path,
    label: &str,
    windows_acl_confirmed: bool,
) -> Result<String> {
    if !path.is_absolute() {
        bail!("{label} path must be absolute.");
    }
    if cfg!(windows) && !windows_acl_confirmed {
        bail!("{label} requires private NTFS ACLs and MCP_WINDOWS_ACL_CONFIRMED=true.");
    }

    let before = std::fs::symlink_metadata(path)
        .map_err(|_| anyhow::anyhow!("{label} could not be inspected."))?;
    validate_metadata(&before, label)?;
    let canonical = std::fs::canonicalize(path)
        .map_err(|_| anyhow::anyhow!("{label} path could not be authorized."))?;
    if !same_path(&canonical, path) {
        bail!("{label} path must be canonical and contain no linked components.");
    }
    validate_private_permissions(&before, label)?;

    let mut file = open_read_no_follow(path)
        .map_err(|_| anyhow::anyhow!("{label} could not be opened safely."))?;
    let opened = file
        .metadata()
        .map_err(|_| anyhow::anyhow!("{label} could not be inspected after opening."))?;
    validate_metadata(&opened, label)?;
    let opened_identity = file_identity(&file)
        .map_err(|_| anyhow::anyhow!("{label} identity could not be verified."))?;
    if opened_identity.links > 1 || opened_identity.reparse_point {
        bail!("{label} must be a regular, single-link file.");
    }
    if !same_observable_metadata(&before, &opened) {
        bail!("{label} changed while it was opened.");
    }

    let mut bytes = Vec::with_capacity(opened.len() as usize);
    file.read_to_end(&mut bytes)
        .map_err(|_| anyhow::anyhow!("{label} could not be read."))?;
    let after = file
        .metadata()
        .map_err(|_| anyhow::anyhow!("{label} could not be inspected after reading."))?;
    let path_after = std::fs::symlink_metadata(path)
        .map_err(|_| anyhow::anyhow!("{label} changed while it was read."))?;
    let path_after_file = open_read_no_follow(path)
        .map_err(|_| anyhow::anyhow!("{label} changed while it was read."))?;
    let path_after_identity = file_identity(&path_after_file)
        .map_err(|_| anyhow::anyhow!("{label} changed while it was read."))?;
    if opened_identity != path_after_identity
        || !same_observable_metadata(&opened, &after)
        || path_after.file_type().is_symlink()
    {
        bail!("{label} changed while it was read.");
    }

    if bytes.ends_with(b"\r\n") {
        bytes.truncate(bytes.len() - 2);
    } else if bytes.ends_with(b"\n") {
        bytes.truncate(bytes.len() - 1);
    }
    if !(MINIMUM_TOKEN_BYTES..=MAXIMUM_TOKEN_BYTES).contains(&bytes.len())
        || bytes.iter().any(|byte| matches!(byte, 0 | b'\r' | b'\n'))
    {
        bail!("{label} must be a single line within the configured byte limits.");
    }
    String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("{label} must contain valid UTF-8."))
}

fn validate_metadata(metadata: &Metadata, label: &str) -> Result<()> {
    if metadata.file_type().is_symlink() || !metadata.is_file() || link_count(metadata) > 1 {
        bail!("{label} must be a regular, single-link file.");
    }
    let length = usize::try_from(metadata.len()).unwrap_or(usize::MAX);
    if !(MINIMUM_TOKEN_BYTES..=MAXIMUM_TOKEN_BYTES).contains(&length) {
        bail!(
            "{label} must contain between {MINIMUM_TOKEN_BYTES} and {MAXIMUM_TOKEN_BYTES} bytes."
        );
    }
    Ok(())
}

#[cfg(unix)]
fn validate_private_permissions(metadata: &Metadata, label: &str) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    if metadata.mode() & 0o077 != 0 {
        bail!("{label} permissions must be 0600 or stricter.");
    }
    if current_user_id().is_none_or(|uid| uid != u64::from(metadata.uid())) {
        bail!("{label} must be owned by the current service account.");
    }
    Ok(())
}

#[cfg(not(unix))]
fn validate_private_permissions(_metadata: &Metadata, _label: &str) -> Result<()> {
    Ok(())
}

fn same_observable_metadata(left: &Metadata, right: &Metadata) -> bool {
    left.len() == right.len()
        && left.modified().ok() == right.modified().ok()
        && link_count(left) == link_count(right)
}

#[cfg(unix)]
fn link_count(metadata: &Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    metadata.nlink()
}

#[cfg(windows)]
fn link_count(_metadata: &Metadata) -> u64 {
    1
}

#[cfg(not(any(unix, windows)))]
fn link_count(_metadata: &Metadata) -> u64 {
    u64::MAX
}

fn same_path(left: &Path, right: &Path) -> bool {
    comparable_path(left) == comparable_path(right)
}

fn comparable_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let value = path.to_string_lossy();
        let without_verbatim = value.strip_prefix(r"\\?\").unwrap_or(&value);
        PathBuf::from(without_verbatim.to_ascii_lowercase())
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn create() -> Self {
            let path = std::env::temp_dir().join(format!(
                "forgemcp-private-token-{}-{}",
                std::process::id(),
                NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).expect("create token fixture");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
                    .expect("make fixture private");
            }
            Self(path)
        }

        fn write_token(&self, name: &str, value: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, value).expect("write token fixture");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                    .expect("make token private");
            }
            path
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn reads_a_canonical_private_single_line_token() {
        let fixture = TestDirectory::create();
        let path = fixture.write_token("token", format!("{}\n", "a".repeat(32)).as_bytes());

        let token = read_private_token_file(&path, "Test token", true).expect("read token");

        assert_eq!(token, "a".repeat(32));
    }

    #[test]
    fn rejects_multiply_linked_tokens() {
        let fixture = TestDirectory::create();
        let original = fixture.write_token("original", "b".repeat(32).as_bytes());
        let alias = fixture.0.join("alias");
        std::fs::hard_link(&original, &alias).expect("create hard link");

        let error = read_private_token_file(&alias, "Test token", true)
            .expect_err("hard-linked token must be rejected");

        assert!(error.to_string().contains("single-link"));
    }
}
