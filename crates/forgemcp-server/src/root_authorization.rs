use anyhow::{Result, bail};
use std::path::{Path, PathBuf};

pub fn authorize_real_directory(path: &Path, label: &str) -> Result<PathBuf> {
    if !path.is_absolute() {
        bail!("{label} path must be absolute.");
    }
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|_| anyhow::anyhow!("{label} must be an existing directory."))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        bail!("{label} must be a real directory, not a link.");
    }
    let canonical = std::fs::canonicalize(path)
        .map_err(|_| anyhow::anyhow!("{label} could not be authorized."))?;
    if crate::config::comparable(&canonical, cfg!(windows))
        != crate::config::comparable(path, cfg!(windows))
    {
        bail!("{label} must not traverse linked directory components.");
    }
    Ok(canonical)
}
