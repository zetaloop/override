use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Component, Path, PathBuf},
    time::SystemTime,
};

use crate::Result;

const MARKER: &str = ".override-source";
const OWNER: &str = "Source directory prepared by override.\n";
const WORKSPACE: &str = "Workspace prepared by override.\n";

fn existing<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub(crate) fn owned(path: &Path) -> bool {
    fs::read_to_string(path.join(MARKER)).is_ok_and(|text| text == OWNER)
}

fn directories(staged: &Path, output: &Path) -> Result<(PathBuf, PathBuf)> {
    let staged = staged.canonicalize()?;
    if !staged.is_dir() {
        return Err("expected a staged directory".into());
    }
    if existing(staged.join(MARKER).symlink_metadata())?.is_some() {
        return Err(format!("reserved source file: {MARKER}").into());
    }
    fs::create_dir_all(output)?;
    if !output.symlink_metadata()?.is_dir() {
        return Err("source output must be a directory, not a symbolic link".into());
    }
    let output = output.canonicalize()?;
    if output.starts_with(&staged) || staged.starts_with(&output) {
        return Err("staged and installed source directories overlap".into());
    }
    Ok((staged, output))
}

fn check_tree(path: &Path) -> Result<()> {
    if fs::read_dir(path)?.next().transpose()?.is_some() && !owned(path) {
        return Err(format!("{} is not a prepared source directory", path.display()).into());
    }
    Ok(())
}

/// Install a staged source tree on the same filesystem, moving changed files.
pub fn sync(staged: impl AsRef<Path>, output: impl AsRef<Path>) -> Result<()> {
    let (staged, output) = directories(staged.as_ref(), output.as_ref())?;
    check_tree(&output)?;
    fs::write(staged.join(MARKER), OWNER)?;
    mirror(&staged, &output, SystemTime::now())
}

/// Mirror the named source trees and update individual files elsewhere in the workspace.
/// Paths are relative to `staged`. Files and trees omitted on the next run are removed.
pub fn sync_workspace(
    staged: impl AsRef<Path>,
    output: impl AsRef<Path>,
    trees: impl IntoIterator<Item = impl AsRef<Path>>,
) -> Result<()> {
    let (staged, output) = directories(staged.as_ref(), output.as_ref())?;
    let mut trees: BTreeSet<PathBuf> = trees.into_iter().map(|p| p.as_ref().to_owned()).collect();
    let mut entries = BTreeSet::new();
    collect(&staged, Path::new(""), &mut trees, &mut entries)?;
    if let Some(path) = trees.first() {
        return Err(format!("missing staged source tree {}", path.display()).into());
    }

    let marker = output.join(MARKER);
    let record = existing(fs::read_to_string(&marker))?;
    let previous: BTreeSet<_> = record
        .as_deref()
        .unwrap_or(WORKSPACE)
        .strip_prefix(WORKSPACE)
        .ok_or("expected a generated workspace")?
        .lines()
        .map(str::to_owned)
        .collect();
    for entry in entries.union(&previous) {
        let dest = destination(&output, entry)?;
        if entry.ends_with('/') && !previous.contains(entry) && dest.is_dir() {
            check_tree(&dest)?;
        }
    }
    for entry in previous.difference(&entries) {
        let path = output.join(entry.trim_end_matches('/'));
        if path.try_exists()? {
            if entry.ends_with('/') {
                fs::remove_dir_all(path)?;
            } else {
                fs::remove_file(path)?;
            }
        }
    }
    let now = SystemTime::now();
    for entry in &entries {
        let path = entry.trim_end_matches('/');
        let from = staged.join(path);
        let to = output.join(path);
        if entry.ends_with('/') {
            fs::create_dir_all(&to)?;
            mirror(&from, &to, now)?;
        } else {
            fs::create_dir_all(to.parent().unwrap())?;
            install_file(
                &from,
                &to,
                &from.metadata()?,
                existing(to.symlink_metadata())?,
                now,
            )?;
        }
    }
    if previous != entries || record.is_none() {
        let mut text = String::from(WORKSPACE);
        for entry in entries {
            text.push_str(&entry);
            text.push('\n');
        }
        fs::write(staged.join(MARKER), text)?;
        fs::rename(staged.join(MARKER), marker)?;
    }
    Ok(())
}

fn destination(output: &Path, entry: &str) -> Result<PathBuf> {
    let path = Path::new(entry);
    if entry.is_empty() || entry.contains(['\n', '\r']) || path.starts_with(MARKER) {
        return Err(format!("invalid workspace entry `{entry}`").into());
    }
    let mut dest = output.to_owned();
    for part in path.components() {
        let Component::Normal(name) = part else {
            return Err(format!("invalid workspace entry `{entry}`").into());
        };
        dest.push(name);
        if dest.is_symlink() {
            return Err(format!("unexpected symbolic link at {}", dest.display()).into());
        }
    }
    Ok(dest)
}

fn collect(
    staged: &Path,
    dir: &Path,
    trees: &mut BTreeSet<PathBuf>,
    entries: &mut BTreeSet<String>,
) -> Result<()> {
    for entry in fs::read_dir(staged.join(dir))? {
        let entry = entry?;
        let path = dir.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() && !trees.remove(&path) {
            collect(staged, &path, trees, entries)?;
            continue;
        }
        if !kind.is_file() && !kind.is_dir() {
            return Err(format!("invalid source entry: {}", path.display()).into());
        }
        let mut name = path
            .to_str()
            .ok_or("non-UTF-8 workspace entry")?
            .replace(std::path::MAIN_SEPARATOR, "/");
        if kind.is_dir() {
            name.push('/');
        }
        entries.insert(name);
    }
    Ok(())
}

fn install_file(
    from: &Path,
    to: &Path,
    new: &fs::Metadata,
    old: Option<fs::Metadata>,
    now: SystemTime,
) -> Result<()> {
    if let Some(old) = old
        && old.len() == new.len()
        && old.permissions() == new.permissions()
        && fs::read(from)? == fs::read(to)?
    {
        return Ok(());
    }
    // An archive can restore an older timestamp when a patch is removed.
    fs::File::options()
        .write(true)
        .open(from)?
        .set_modified(now)?;
    fs::rename(from, to)?;
    Ok(())
}

fn mirror(staged: &Path, output: &Path, now: SystemTime) -> Result<()> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(staged)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if !meta.is_dir() && !meta.is_file() {
            return Err(format!("invalid source entry: {}", entry.path().display()).into());
        }
        files.insert(entry.file_name(), (meta, None));
    }
    for entry in fs::read_dir(output)? {
        let entry = entry?;
        let old = entry.metadata()?;
        if let Some((new, previous)) = files.get_mut(&entry.file_name())
            && new.file_type() == old.file_type()
        {
            *previous = Some(old);
        } else if old.is_dir() {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    for (name, (new, old)) in files {
        let from = staged.join(&name);
        let to = output.join(name);
        if new.is_dir() {
            if old.is_none() {
                fs::create_dir(&to)?;
            }
            mirror(&from, &to, now)?;
        } else {
            install_file(&from, &to, &new, old, now)?;
        }
    }
    Ok(())
}
