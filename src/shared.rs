//! Device content paths and one-way migration of official catalogues.

use crate::catalog::{default_catalog_url, managed_path, plain_name, INSTALLED, SYNCED};
use std::ffi::OsString;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(test)]
mod tests;

/// Device-wide app content directory, when supplied by the launcher.
pub fn shared_dir() -> Option<PathBuf> {
    std::env::var_os("GIZLET_SHARED_DIR").filter(|v| !v.is_empty()).map(PathBuf::from)
}

pub(crate) fn broker_cli() -> Option<OsString> {
    if !cfg!(target_os = "linux") || std::env::var_os("GIZLET_BROKER").is_none_or(|v| v.is_empty()) {
        return None;
    }
    Some(std::env::var_os("GIZLET_CLI").filter(|v| !v.is_empty()).unwrap_or_else(|| "gizlet".into()))
}

/// Selects the **base** for public app content. Pass the result to
/// [`crate::library_root`] with the same `subdir` (`None` for Library,
/// `Some("lingo")` for Vocabulary). Always keep personal data in `save`.
///
/// Only use `official = true` for the app's exact default catalogue URL.
/// A custom catalogue, or a launcher without a shared dir, uses `save`.
/// Migration errors leave remaining downloads in place for the next launch.
pub fn content_dir(save: &Path, subdir: Option<&str>, official: bool) -> io::Result<PathBuf> {
    let Some(shared) = shared_dir().filter(|_| official) else { return Ok(save.to_owned()) };
    migrate(save, &shared, subdir, broker_cli().as_deref())?;
    Ok(shared)
}

fn checked_dir(root: &Path, rel: &str) -> io::Result<PathBuf> {
    managed_path(root, Path::new(rel)).map_err(|e| io::Error::other(format!("invalid library path: {e:?}")))
}

fn metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() || m.is_file() => Ok(Some(m)),
        Ok(_) => Err(io::Error::other(format!("unexpected link or special file: {}", path.display()))),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

// An override may have populated the profile before the app switched back to
// its official URL. Missing/unknown provenance must never be made public.
fn official_source(dir: &Path, url: &str) -> io::Result<bool> {
    let marker = dir.join(SYNCED);
    if !metadata(&marker)?.is_some_and(|m| m.is_file()) {
        return Ok(false);
    }
    let sync = serde_json::from_slice::<serde_json::Value>(&fs::read(marker)?);
    Ok(sync.is_ok_and(|s| s.get("url").and_then(|v| v.as_str()) == Some(url)))
}

fn migrate(save: &Path, shared: &Path, subdir: Option<&str>, cli: Option<&std::ffi::OsStr>) -> io::Result<()> {
    let (rel, project) = match subdir {
        None | Some("") => ("library", "my-pocket-library"),
        Some("lingo") => ("library/lingo", "my-pocket-vocabulary"),
        _ => return Err(io::Error::new(ErrorKind::InvalidInput, "unknown library subdirectory")),
    };
    let old = checked_dir(save, rel)?;
    let dest = checked_dir(shared, rel)?;
    let url = default_catalog_url(project);
    let exists = old.try_exists()?;
    if old == dest || (exists && !official_source(&old, &url)?) {
        return Ok(());
    }
    let source = if let Some(cli) = cli {
        // Separate bind mounts cannot be renamed across from the app sandbox.
        // Ask even when `old` is gone: the broker may return a pending import
        // from a process killed between the rename and the merge.
        let out = Command::new(cli).args(["shared", "migrate", rel, "--json"]).output()?;
        if !out.status.success() {
            return Err(io::Error::other(String::from_utf8_lossy(&out.stderr).into_owned()));
        }
        let reply = serde_json::from_slice::<serde_json::Value>(&out.stdout)?;
        let import = match reply.get("import") {
            Some(serde_json::Value::Null) => return Ok(()),
            Some(serde_json::Value::String(s)) => s,
            _ => return Err(io::Error::other("invalid migration response")),
        };
        let profile = import.strip_prefix(".gizlet-import/").and_then(|p| p.strip_suffix(&format!("/{rel}")));
        if !profile.is_some_and(plain_name) {
            return Err(io::Error::other("invalid migration import path"));
        }
        let staged = checked_dir(shared, import)?;
        if !official_source(&staged, &url)? {
            return Err(io::Error::other("unverified migration source"));
        }
        staged
    } else if exists {
        old
    } else {
        return Ok(());
    };
    if !dest.try_exists()? {
        fs::create_dir_all(dest.parent().unwrap())?;
        return fs::rename(source, dest);
    }
    // Keep the old sync marker until every move has succeeded. A retry after
    // an error can then safely verify and continue with the remaining items.
    if merge(&source, &dest)? {
        if metadata(&dest.join(SYNCED))?.is_none() {
            fs::rename(source.join(SYNCED), dest.join(SYNCED))?;
        }
        fs::remove_dir_all(source)?;
    }
    Ok(())
}

// Only remove legacy copies when their contents are present in the shared
// tree. Avoid hashing large episodes if their stamps already disagree.
fn same_file(src: &Path, dst: &Path) -> io::Result<bool> {
    let Some(a) = metadata(src)? else { return Ok(false) };
    let Some(b) = metadata(dst)? else { return Ok(false) };
    Ok(a.is_file()
        && b.is_file()
        && a.len() == b.len()
        && crate::catalog::file_sha(src).is_some_and(|sha| crate::catalog::file_sha(dst).as_ref() == Some(&sha)))
}

fn duplicate_episode(src: &Path, dst: &Path) -> io::Result<bool> {
    if !same_file(&src.join(INSTALLED), &dst.join(INSTALLED))? {
        return Ok(false);
    }
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        if !same_file(&entry.path(), &dst.join(entry.file_name()))? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Move missing subtrees whole. A stamped episode is indivisible, even if
/// another profile installed a different edition with different filenames.
/// Return false for ambiguous conflicts so the old tree is kept for recovery.
fn merge(source: &Path, dest: &Path) -> io::Result<bool> {
    let mut clean = true;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let src = entry.path();
        let dst = dest.join(entry.file_name());
        let kind = metadata(&src)?.ok_or_else(|| io::Error::other("migration source disappeared"))?;
        if entry.file_name() == SYNCED {
            continue;
        }
        match metadata(&dst)? {
            None => fs::rename(src, dst)?,
            Some(other) if kind.is_dir() && other.is_dir() => {
                let installed = |dir: &Path| metadata(&dir.join(INSTALLED)).map(|m| m.is_some_and(|m| m.is_file()));
                if installed(&dst)? {
                    if duplicate_episode(&src, &dst)? {
                        fs::remove_dir_all(src)?;
                    } else {
                        clean = false;
                    }
                    continue;
                }
                if installed(&src)? {
                    if fs::read_dir(&dst)?.next().is_none() {
                        fs::remove_dir(&dst)?;
                        fs::rename(src, dst)?;
                    } else {
                        clean = false;
                    }
                } else {
                    clean &= merge(&src, &dst)?;
                }
            }
            Some(other) if kind.is_file() && other.is_file() => clean &= same_file(&src, &dst)?,
            Some(_) => clean = false,
        }
    }
    Ok(clean)
}
