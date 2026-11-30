use std::{
    collections::{HashMap, HashSet},
    error::Error,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use crate::{
    artifacts::{
        ArtifactCheckout, ArtifactFileData, STATE_FILE, is_link, lock_checkout, read_checkout,
        valid_path, write_checkout,
    },
    save_attachment_to,
    workspace::Workspace,
};

pub fn pull(
    db: &Workspace,
    member: i64,
    artifact: i64,
    version: i64,
    destination: &Path,
) -> Result<(), Box<dyn Error>> {
    let _lease = lock_checkout(destination)?;
    install(db, member, artifact, version, destination, None)
}

/// Refreshes the working tree after a merge. The caller holds the checkout lease.
pub fn refresh_merged_checkout(
    db: &Workspace,
    member: i64,
    destination: &Path,
    prior: Option<&ArtifactCheckout>,
    published: &ArtifactCheckout,
    working_files: &[ArtifactFileData],
) -> Result<(), Box<dyn Error>> {
    install(
        db,
        member,
        published.artifact,
        published.version,
        destination,
        Some(WorkingTree {
            prior,
            files: working_files,
        }),
    )
}

struct WorkingTree<'a> {
    prior: Option<&'a ArtifactCheckout>,
    files: &'a [ArtifactFileData],
}

fn install(
    db: &Workspace,
    member: i64,
    artifact: i64,
    version: i64,
    destination: &Path,
    working_tree: Option<WorkingTree<'_>>,
) -> Result<(), Box<dyn Error>> {
    let workspace = db.artifact_workspace_id()?;
    let exists = match fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.is_dir() && !is_link(&metadata) => true,
        Ok(_) => return Err("Choose a regular directory for this pull.".into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    let destination = if exists {
        destination.canonicalize()?
    } else {
        let name = destination
            .file_name()
            .ok_or("Choose a named directory for this pull.")?;
        let parent = destination
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        parent.canonicalize()?.join(name)
    };
    let parent = destination
        .parent()
        .ok_or("Choose a directory below a filesystem root.")?;
    let prior = if exists {
        read_checkout(&destination)?
    } else {
        None
    };
    if let Some(tree) = &working_tree
        && (!exists || prior.as_ref() != tree.prior)
    {
        return Err("The checkout changed while publishing. Its files were left in place.".into());
    }
    if let Some(prior) = &prior
        && (prior.workspace != workspace || prior.artifact != artifact)
    {
        return Err(
            "This directory already contains a checkout of another artifact or workspace.".into(),
        );
    }
    let base = match (&working_tree, &prior) {
        (None, Some(prior)) => db.artifact_files(member, artifact, prior.version)?,
        _ => Vec::new(),
    };
    let verify_checkout = |folder: &Path| {
        let current = read_checkout(folder)?;
        if let Some(tree) = &working_tree {
            if current.as_ref() != tree.prior {
                return Err("The checkout marker changed during the refresh.".into());
            }
            let expected: HashMap<_, _> = tree
                .files
                .iter()
                .map(|file| (file.path.as_str(), file.bytes.as_slice()))
                .collect();
            return check_clean(
                folder,
                expected
                    .iter()
                    .map(|(&path, bytes)| (path, bytes.len() as i64))
                    .collect(),
                |path, bytes| Ok(expected[path] == bytes),
            );
        }
        match (&prior, current) {
            (Some(prior), Some(current))
                if current.workspace == prior.workspace
                    && current.artifact == prior.artifact
                    && current.version == prior.version =>
            {
                check_clean(
                    folder,
                    base.iter()
                        .map(|file| (file.path.as_str(), file.size))
                        .collect(),
                    |path, bytes| {
                        Ok(db.artifact_file(member, artifact, prior.version, path)? == bytes)
                    },
                )
            }
            (None, None) if fs::read_dir(folder)?.next().is_none() => Ok(Vec::new()),
            (None, None) => Err("This directory is not empty and has no artifact checkout.".into()),
            _ => Err("The checkout changed during the pull. Try again.".into()),
        }
    };
    let preserved = if exists {
        verify_checkout(&destination)?
    } else {
        Vec::new()
    };
    if working_tree.is_none() && prior.as_ref().is_some_and(|prior| prior.version == version) {
        return Ok(());
    }

    let scratch = tempfile::Builder::new()
        .prefix(".raft-pull-")
        .tempdir_in(parent)?;
    let staged = scratch.path().join("next");
    fs::create_dir(&staged)?;
    for file in db.artifact_files(member, artifact, version)? {
        if !valid_path(&file.path) {
            return Err(format!("Unsupported artifact path {:?}.", file.path).into());
        }
        let path = staged.join(&file.path);
        fs::create_dir_all(path.parent().expect("staged file has a parent"))?;
        let bytes = db.artifact_file(member, artifact, version, &file.path)?;
        save_attachment_to(&path, &bytes)?;
    }
    write_checkout(
        &staged,
        &ArtifactCheckout {
            workspace,
            artifact,
            version,
        },
    )?;
    for entry in &preserved {
        let path = staged.join(entry);
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            _ => {
                return Err(format!(
                    "The new revision conflicts with a local item at {}.",
                    entry.display()
                )
                .into());
            }
        }
        let Some(parent) = path.parent() else {
            continue;
        };
        fs::create_dir_all(parent)?;
    }

    if !exists {
        if fs::symlink_metadata(&destination).is_ok() {
            return Err("The destination was created during the pull. Try again.".into());
        }
        fs::rename(staged, destination)?;
        return Ok(());
    }

    let original = scratch.path().join("previous");
    fs::rename(&destination, &original)?;
    let mut moved = Vec::new();
    let installed = (|| -> Result<(), Box<dyn Error>> {
        let mut current = verify_checkout(&original)?;
        current.sort_unstable();
        if current != preserved {
            return Err("The checkout changed during the pull. Try again.".into());
        }
        for entry in &preserved {
            fs::rename(original.join(entry), staged.join(entry))?;
            moved.push(entry);
        }
        if fs::symlink_metadata(&destination).is_ok() {
            return Err("The destination was created during the pull.".into());
        }
        fs::rename(&staged, &destination)?;
        Ok(())
    })();
    if let Err(error) = installed {
        let restored = restore_checkout(&original, &staged, &destination, &moved);
        if let Err(restore_error) = restored {
            let recovery = scratch.keep();
            return Err(format!("Pull failed: {error}. Restoration failed: {restore_error}. Your files are preserved in {}.", recovery.display()).into());
        }
        return Err(error);
    }
    Ok(())
}

fn restore_checkout(
    original: &Path,
    staged: &Path,
    destination: &Path,
    moved: &[&PathBuf],
) -> io::Result<()> {
    for entry in moved.iter().rev() {
        let from = staged.join(entry);
        let to = original.join(entry);
        if fs::symlink_metadata(&to).is_ok() {
            return Err(io::Error::other("A recovery path is already occupied."));
        }
        fs::rename(from, to)?;
    }
    match fs::symlink_metadata(destination) {
        Ok(_) => return Err(io::Error::other("The destination is already occupied.")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    fs::rename(original, destination)
}

fn check_clean(
    directory: &Path,
    mut expected: HashMap<&str, i64>,
    matches_bytes: impl Fn(&str, &[u8]) -> Result<bool, Box<dyn Error>>,
) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let folders: HashSet<_> = expected
        .keys()
        .flat_map(|&path| {
            path.match_indices('/')
                .map(move |(index, _)| &path[..index])
        })
        .collect();
    let mut pending = vec![(directory.to_owned(), String::new())];
    let mut preserve = Vec::new();
    while let Some((folder, prefix)) = pending.pop() {
        let mut iter = fs::read_dir(&folder)?.peekable();
        if iter.peek().is_none()
            && !prefix.is_empty()
            && !folders.contains(prefix.trim_end_matches('/'))
        {
            preserve.push(PathBuf::from(prefix.trim_end_matches('/')));
            continue;
        }
        for entry in iter {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| "The checkout contains a non-UTF-8 filename.")?;
            let key = format!("{prefix}{name}");
            if key == STATE_FILE {
                continue;
            }
            let tracked = expected.get(key.as_str()).copied();
            let known_folder = folders.contains(key.as_str());
            if tracked.is_none()
                && !known_folder
                && (name.starts_with('.') || name == "node_modules")
            {
                preserve.push(PathBuf::from(key));
                continue;
            }
            let metadata = fs::symlink_metadata(entry.path())?;
            if is_link(&metadata) {
                return Err(dirty(&key).into());
            }
            if metadata.is_dir() && tracked.is_none() {
                pending.push((entry.path(), format!("{key}/")));
                continue;
            }
            let size = tracked.ok_or_else(|| dirty(&key))?;
            if !metadata.is_file() || i64::try_from(metadata.len()).ok() != Some(size) {
                return Err(dirty(&key).into());
            }
            let mut bytes = Vec::new();
            fs::File::open(entry.path())?
                .take(metadata.len() + 1)
                .read_to_end(&mut bytes)?;
            if !matches_bytes(&key, &bytes)? {
                return Err(dirty(&key).into());
            }
            expected.remove(key.as_str());
        }
    }
    if let Some((path, _)) = expected.into_iter().min_by_key(|(path, _)| *path) {
        return Err(dirty(path).into());
    }
    preserve.sort_unstable();
    Ok(preserve)
}

fn dirty(path: &str) -> String {
    format!(
        "The checkout has unpushed changes at {path:?}. Push your changes or choose another directory."
    )
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollback_restores_moved_local_items_and_never_displaces_a_new_destination() {
        let scratch = tempfile::tempdir().unwrap();
        let original = scratch.path().join("previous");
        let staged = scratch.path().join("next");
        let destination = scratch.path().join("checkout");
        fs::create_dir(&original).unwrap();
        fs::create_dir(&staged).unwrap();
        fs::write(original.join("index.md"), "old contents").unwrap();
        fs::write(staged.join(".local"), "local settings").unwrap();
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join("unexpected.txt"), "new destination").unwrap();

        let path = PathBuf::from(".local");
        assert!(restore_checkout(&original, &staged, &destination, &[&path]).is_err());
        assert_eq!(
            fs::read_to_string(original.join(&path)).unwrap(),
            "local settings"
        );
        assert_eq!(
            fs::read_to_string(destination.join("unexpected.txt")).unwrap(),
            "new destination"
        );
        fs::remove_file(destination.join("unexpected.txt")).unwrap();
        fs::remove_dir(&destination).unwrap();
        restore_checkout(&original, &staged, &destination, &[]).unwrap();
        assert_eq!(
            fs::read_to_string(destination.join("index.md")).unwrap(),
            "old contents"
        );
        assert_eq!(
            fs::read_to_string(destination.join(&path)).unwrap(),
            "local settings"
        );
    }
}
