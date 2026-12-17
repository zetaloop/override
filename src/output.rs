use std::{collections::BTreeMap, ffi::OsStr, fs, io, path::Path, time::SystemTime};

use crate::Result;

const MARKER: &str = ".override-source";
const OWNER: &str = "Source directory prepared by override.\n";

pub(crate) fn owned(path: &Path) -> bool {
    fs::read_to_string(path.join(MARKER)).is_ok_and(|text| text == OWNER)
}

/// Install a staged source tree on the same filesystem, moving changed files.
pub fn sync(staged: impl AsRef<Path>, output: impl AsRef<Path>) -> Result<()> {
    let staged = staged.as_ref().canonicalize()?;
    let output = output.as_ref();
    fs::create_dir_all(output)?;
    if !output.symlink_metadata()?.is_dir() {
        return Err("source output must be a directory, not a symbolic link".into());
    }
    let output = output.canonicalize()?;
    if output.starts_with(&staged) || staged.starts_with(&output) {
        return Err("staged and installed source directories overlap".into());
    }
    let marker = output.join(MARKER);
    if fs::read_dir(&output)?.next().transpose()?.is_none() {
        fs::write(&marker, OWNER)?;
    } else if !owned(&output) {
        return Err(format!("{} is not a prepared source directory", output.display()).into());
    }
    install(&staged, &output, SystemTime::now(), true)
}

fn install(staged: &Path, output: &Path, now: SystemTime, root: bool) -> Result<()> {
    let mut files = fs::read_dir(staged)?
        .map(|e| {
            let e = e?;
            Ok((e.file_name(), e.path().symlink_metadata()?))
        })
        .collect::<io::Result<BTreeMap<_, _>>>()?;
    if root && files.contains_key(OsStr::new(MARKER)) {
        return Err(format!("reserved source file: {MARKER}").into());
    }
    for entry in fs::read_dir(output)? {
        let entry = entry?;
        let name = entry.file_name();
        if root && name == MARKER {
            continue;
        }
        let old = entry.path().symlink_metadata()?;
        if let Some(new) = files.get(&name)
            && new.file_type() == old.file_type()
        {
            if new.is_file()
                && new.len() == old.len()
                && new.permissions() == old.permissions()
                && fs::read(staged.join(&name))? == fs::read(entry.path())?
            {
                files.remove(&name);
            }
        } else if old.is_dir() {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    for (name, new) in files {
        let from = staged.join(&name);
        let to = output.join(name);
        if new.is_dir() {
            fs::create_dir_all(&to)?;
            install(&from, &to, now, false)?;
        } else if new.is_file() {
            // An archive can restore an older timestamp when a patch is removed.
            fs::File::options()
                .write(true)
                .open(&from)?
                .set_modified(now)?;
            fs::rename(from, to)?;
        } else {
            return Err(format!("invalid source entry: {}", from.display()).into());
        }
    }
    Ok(())
}
