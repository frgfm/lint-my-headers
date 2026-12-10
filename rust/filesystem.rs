use crate::model::{Language, Settings};
use ignore::WalkBuilder;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, Metadata, Permissions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
use tempfile::TempPath;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(windows)]
use std::os::windows::fs::MetadataExt;

fn linked(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    if metadata.file_attributes() & 0x400 != 0 {
        return true;
    }
    metadata.file_type().is_symlink()
}

fn walk(
    root: &Path,
    candidates: &mut Vec<PathBuf>,
    ignored: &[PathBuf],
    respect_gitignore: bool,
) -> io::Result<()> {
    let key = absolute_key(root)?;
    if ignored.iter().any(|folder| key.starts_with(folder)) {
        return Ok(());
    }
    let ignored = ignored.to_vec();
    let filter_error = Arc::new(Mutex::new(None));
    let reported_error = Arc::clone(&filter_error);
    let mut builder = WalkBuilder::new(root);
    builder
        .standard_filters(false)
        .hidden(false)
        .parents(true)
        .ignore(false)
        .git_ignore(respect_gitignore)
        .git_global(false)
        .git_exclude(false)
        .require_git(false)
        .follow_links(false);
    builder.filter_entry(move |entry| {
        #[cfg(windows)]
        let is_link = match fs::symlink_metadata(entry.path()) {
            Ok(metadata) => linked(&metadata),
            Err(error) => {
                if let Ok(mut slot) = reported_error.lock() {
                    slot.get_or_insert(error);
                }
                return false;
            }
        };
        #[cfg(not(windows))]
        let is_link = entry.file_type().is_some_and(|kind| kind.is_symlink());
        if is_link {
            return false;
        }
        if !entry.file_type().is_some_and(|kind| kind.is_dir()) {
            return true;
        }
        let key = match absolute_key(entry.path()) {
            Ok(key) => key,
            Err(error) => {
                if let Ok(mut slot) = reported_error.lock() {
                    slot.get_or_insert(error);
                }
                return false;
            }
        };
        if ignored.iter().any(|folder| key.starts_with(folder)) {
            return false;
        }
        true
    });
    for entry in builder.build() {
        let entry = entry.map_err(|error| io::Error::other(error.to_string()))?;
        if let Some(error) = entry.error() {
            return Err(io::Error::other(error.to_string()));
        }
        let Some(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_file() && Language::from_path(entry.path()).is_some() {
            candidates.push(entry.path().to_path_buf());
        }
    }
    if let Some(error) = filter_error
        .lock()
        .map_err(|_| io::Error::other("discovery filter lock was poisoned"))?
        .take()
    {
        return Err(error);
    }
    Ok(())
}

fn absolute_key(path: &Path) -> io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    #[cfg(windows)]
    let absolute = PathBuf::from(absolute.to_string_lossy().to_lowercase());
    Ok(absolute)
}

pub fn discover(settings: &Settings) -> Result<Vec<PathBuf>, String> {
    let mut paths = discover_unsorted(settings)?;
    paths.sort_by_cached_key(|path| path.to_string_lossy().replace('\\', "/"));
    Ok(paths)
}

pub(crate) fn discover_unsorted(settings: &Settings) -> Result<Vec<PathBuf>, String> {
    if settings.paths.is_empty() {
        return Err("Please specify at least one path to inspect".into());
    }
    let ignored_folders = settings
        .ignore_folders
        .iter()
        .map(|path| absolute_key(path))
        .collect::<io::Result<Vec<_>>>()
        .map_err(|error| error.to_string())?;
    let mut paths = HashMap::new();
    for path in &settings.paths {
        let metadata = fs::metadata(path)
            .map_err(|error| format!("Invalid path: {}: {error}", path.display()))?;
        let mut candidates = Vec::new();
        if metadata.is_dir() {
            if linked(&fs::symlink_metadata(path).map_err(|error| error.to_string())?) {
                return Err(format!(
                    "Refusing symlink or reparse-point directory: {}",
                    path.display()
                ));
            }
            walk(
                path,
                &mut candidates,
                &ignored_folders,
                settings.respect_gitignore,
            )
            .map_err(|error| error.to_string())?;
        } else if metadata.is_file() {
            candidates.push(path.clone());
        } else {
            return Err(format!("Invalid path: {}", path.display()));
        }
        for candidate in candidates {
            if !Language::enabled_for_path(&candidate, &settings.languages) {
                continue;
            }
            let key = absolute_key(&candidate).map_err(|error| error.to_string())?;
            if candidate.file_name().is_some_and(|name| {
                settings
                    .ignore_files
                    .iter()
                    .any(|ignored| name == ignored.as_str())
            }) || ignored_folders.iter().any(|folder| key.starts_with(folder))
            {
                continue;
            }
            paths.entry(key).or_insert(candidate);
        }
    }
    Ok(paths.into_values().collect())
}

#[derive(Debug, PartialEq, Eq)]
struct Stamp {
    size: u64,
    modified: SystemTime,
    readonly: bool,
    #[cfg(unix)]
    unix: (u64, u64, u32, u64, i64, i64),
    #[cfg(windows)]
    windows: (u32, u64),
}

fn stamp(metadata: &Metadata) -> io::Result<Stamp> {
    Ok(Stamp {
        size: metadata.len(),
        modified: metadata.modified()?,
        readonly: metadata.permissions().readonly(),
        #[cfg(unix)]
        unix: (
            metadata.dev(),
            metadata.ino(),
            metadata.mode(),
            metadata.nlink(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        ),
        #[cfg(windows)]
        windows: (metadata.file_attributes(), metadata.creation_time()),
    })
}

#[cfg(unix)]
fn link_count(_file: &File, metadata: &Metadata) -> io::Result<u64> {
    Ok(metadata.nlink())
}

#[cfg(windows)]
fn link_count(file: &File, _metadata: &Metadata) -> io::Result<u64> {
    Ok(winapi_util::file::information(file)?.number_of_links())
}

#[cfg(not(any(unix, windows)))]
fn link_count(_file: &File, _metadata: &Metadata) -> io::Result<u64> {
    Ok(0)
}

#[cfg(windows)]
type FileId = (u64, [u8; 16]);

#[cfg(windows)]
fn file_id(file: &File) -> io::Result<FileId> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ID_INFO, FileIdInfo, GetFileInformationByHandleEx,
    };

    let mut info = FILE_ID_INFO::default();
    // The live file handle and writable buffer remain valid for this call.
    let success = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if success == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((info.VolumeSerialNumber, info.FileId.Identifier))
}

#[derive(Debug)]
struct Identity {
    stamp: Stamp,
    links: u64,
    permissions: Permissions,
    #[cfg(windows)]
    file_id: FileId,
    // Keep Windows IDs valid until the original snapshot is released.
    #[cfg(windows)]
    _handle: File,
}

#[derive(Debug)]
pub struct Snapshot {
    pub bytes: Vec<u8>,
    pub unsafe_reason: Option<String>,
    pub staged: Option<TempPath>,
    identity: Option<Identity>,
}

impl Snapshot {
    pub(crate) fn claim_target(&mut self, targets: &mut HashSet<(u64, u128)>) {
        #[cfg(unix)]
        let key = self
            .identity
            .as_ref()
            .map(|id| (id.stamp.unix.0, u128::from(id.stamp.unix.1)));
        #[cfg(windows)]
        let key = self
            .identity
            .as_ref()
            .map(|id| (id.file_id.0, u128::from_ne_bytes(id.file_id.1)));
        #[cfg(not(any(unix, windows)))]
        let key: Option<(u64, u128)> = None;
        if key.is_some_and(|key| !targets.insert(key)) {
            self.unsafe_reason = Some("repair target selected more than once".into());
            self.identity = None;
        }
    }
}

fn unsafe_path(
    path: &Path,
    metadata: &Metadata,
    links: u64,
    project_root: &Path,
) -> io::Result<Option<String>> {
    if linked(metadata) {
        return Ok(Some("repair target is a symlink or reparse point".into()));
    }
    if !metadata.is_file() {
        return Ok(Some("repair target is not a regular file".into()));
    }
    if links == 0 {
        return Ok(Some("repair target has no supported file identity".into()));
    }
    if links != 1 {
        return Ok(Some(format!("repair target has {links} hard links")));
    }
    let absolute = std::path::absolute(path)?;
    let root = std::path::absolute(project_root)?;
    for parent in absolute.ancestors().skip(1) {
        if Some(parent) == root.parent() || parent.parent().is_none() {
            break;
        }
        if linked(&fs::symlink_metadata(parent)?) {
            return Ok(Some(
                "repair target traverses a symlink or reparse-point parent".into(),
            ));
        }
    }
    Ok(None)
}

/// The first half of a guarded `read`, so callers can inspect bytes before `finish`.
pub struct Opened {
    pub bytes: Vec<u8>,
    before: Metadata,
    file: File,
    opened: Metadata,
    links: u64,
    #[cfg(windows)]
    original_id: FileId,
}

pub fn read(path: &Path, project_root: &Path) -> io::Result<Snapshot> {
    finish(open(path)?, path, project_root)
}

pub fn open(path: &Path) -> io::Result<Opened> {
    let before = fs::symlink_metadata(path)?;
    let mut file = File::open(path)?;
    let opened = file.metadata()?;
    #[cfg(windows)]
    let original_id = file_id(&file)?;
    let links = link_count(&file, &opened)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve(opened.len().try_into().unwrap_or(0))
        .map_err(io::Error::other)?;
    // Capacity is already reserved; avoid File's extra metadata/seek size hint.
    (&mut file).take(u64::MAX).read_to_end(&mut bytes)?;
    Ok(Opened {
        bytes,
        before,
        file,
        opened,
        links,
        #[cfg(windows)]
        original_id,
    })
}

pub fn finish(opened: Opened, path: &Path, project_root: &Path) -> io::Result<Snapshot> {
    let Opened {
        bytes,
        before,
        file,
        opened,
        links,
        #[cfg(windows)]
        original_id,
    } = opened;
    let read_metadata = file.metadata()?;
    let after = fs::symlink_metadata(path)?;
    let mut unsafe_reason = unsafe_path(path, &after, links, project_root)?;
    let current_stamp = stamp(&after)?;
    if unsafe_reason.is_none()
        && (stamp(&before)? != current_stamp
            || stamp(&opened)? != current_stamp
            || stamp(&read_metadata)? != current_stamp
            || link_count(&file, &read_metadata)? != links)
    {
        unsafe_reason = Some("repair target changed while it was read".into());
    }
    #[cfg(windows)]
    if unsafe_reason.is_none() && original_id != file_id(&File::open(path)?)? {
        unsafe_reason = Some("repair target changed while it was read".into());
    }
    let identity = unsafe_reason.is_none().then(|| Identity {
        stamp: current_stamp,
        links,
        permissions: after.permissions(),
        #[cfg(windows)]
        file_id: original_id,
        #[cfg(windows)]
        _handle: file,
    });
    Ok(Snapshot {
        bytes,
        unsafe_reason,
        staged: None,
        identity,
    })
}

#[derive(Debug)]
pub enum RepairError {
    Unsafe(String),
    Io(io::Error),
}

impl From<io::Error> for RepairError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub(crate) fn is_current(
    path: &Path,
    original: &Snapshot,
    project_root: &Path,
) -> io::Result<bool> {
    let current = read(path, project_root)?;
    Ok(current
        .identity
        .as_ref()
        .zip(original.identity.as_ref())
        .is_some_and(|(current_id, original_id)| {
            #[cfg(windows)]
            if current_id.file_id != original_id.file_id {
                return false;
            }
            current_id.stamp == original_id.stamp
                && current_id.links == original_id.links
                && current.bytes == original.bytes
        }))
}

// std's sync_all is a full drive flush on macOS, ~3 ms per file; fsync(2) is not.
#[cfg(target_os = "macos")]
fn sync_staged(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    unsafe extern "C" {
        fn fsync(fd: i32) -> i32;
    }
    // The descriptor is open for the whole call.
    if unsafe { fsync(file.as_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "macos"))]
fn sync_staged(file: &File) -> io::Result<()> {
    file.sync_all()
}

/// Whether repairs are staged, flushed once by `barrier`, then committed.
pub const DEFERRED: bool = cfg!(target_os = "macos");

/// One drive flush that makes every file passed to `sync_staged` durable on macOS.
pub fn barrier(staged: &Path) -> io::Result<()> {
    if cfg!(target_os = "macos") {
        // A clean file's full sync is a no-op, so dirty a scratch file to force the flush.
        let mut scratch = tempfile::tempfile_in(staged.parent().unwrap_or(Path::new(".")))?;
        scratch.write_all(&[0])?;
        scratch.sync_all()?;
    }
    Ok(())
}

/// Writes the repair beside `path`; `commit` publishes it. `None` means nothing to write.
pub fn stage(
    path: &Path,
    original: &Snapshot,
    repaired: &[u8],
    project_root: &Path,
) -> Result<Option<TempPath>, RepairError> {
    let identity = original.identity.as_ref().ok_or_else(|| {
        RepairError::Unsafe(
            original
                .unsafe_reason
                .clone()
                .unwrap_or_else(|| "repair target is unsafe".into()),
        )
    })?;
    if !is_current(path, original, project_root)? {
        return Err(RepairError::Unsafe(
            "repair target changed before writing".into(),
        ));
    }
    if original.bytes == repaired {
        return Ok(None);
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut temporary = tempfile::Builder::new()
        .prefix(".lmh-")
        .tempfile_in(parent)?;
    temporary.write_all(repaired)?;
    temporary
        .as_file()
        .set_permissions(identity.permissions.clone())?;
    sync_staged(temporary.as_file())?;
    Ok(Some(temporary.into_temp_path()))
}

pub fn commit(
    path: &Path,
    original: &Snapshot,
    mut staged: TempPath,
    project_root: &Path,
) -> Result<(), RepairError> {
    if !is_current(path, original, project_root)? {
        return Err(RepairError::Unsafe(
            "repair target changed before replacement".into(),
        ));
    }
    // std supports replacing an open Windows target; tempfile::persist does not.
    fs::rename(&staged, path)?;
    staged.disable_cleanup(true);
    Ok(())
}

/// Stage and publish one repair at once, for platforms without a cheap `sync_staged`.
pub fn replace(
    path: &Path,
    original: &Snapshot,
    repaired: &[u8],
    project_root: &Path,
) -> Result<(), RepairError> {
    let Some(staged) = stage(path, original, repaired, project_root)? else {
        return Ok(());
    };
    barrier(&staged)?;
    commit(path, original, staged, project_root)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(root: &Path) -> Settings {
        Settings {
            owner: "Owner".into(),
            year: 2020,
            creation_year: None,
            license: None,
            license_notice: None,
            license_path: root.join("LICENSE"),
            paths: vec![root.to_path_buf()],
            languages: vec![Language::Python],
            ignore_files: vec!["ignored.py".into()],
            ignore_folders: vec![root.join("skip")],
            respect_gitignore: false,
            project_root: root.to_path_buf(),
            config_path: None,
        }
    }

    #[test]
    fn discovery_is_sorted_deduplicated_and_honors_ignores() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("skip")).unwrap();
        for name in [
            "z.py",
            "a.py",
            ".py",
            "other.txt",
            "gitignored.py",
            "ignored.py",
            "skip/a.py",
        ] {
            fs::write(root.path().join(name), b"content").unwrap();
        }
        fs::write(root.path().join(".gitignore"), "gitignored.py\n").unwrap();
        let mut settings = settings(root.path());
        settings.paths.push(root.path().join("./a.py"));
        #[cfg(unix)]
        let blocked = {
            use std::os::unix::fs::PermissionsExt;
            let path = root.path().join("skip");
            let permissions = fs::metadata(&path).unwrap().permissions();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o0)).unwrap();
            (path, permissions)
        };
        let found = discover(&settings);
        #[cfg(unix)]
        fs::set_permissions(blocked.0, blocked.1).unwrap();
        assert_eq!(
            found.unwrap(),
            vec![
                root.path().join(".py"),
                root.path().join("a.py"),
                root.path().join("gitignored.py"),
                root.path().join("z.py")
            ]
        );
        settings.ignore_folders.push(root.path().to_path_buf());
        assert!(discover(&settings).unwrap().is_empty());
    }

    #[test]
    fn gitignore_respects_nested_rules_and_explicit_file_selection() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("nested");
        fs::create_dir(&nested).unwrap();
        fs::write(root.path().join(".gitignore"), "*.py\n!.hidden.py\n").unwrap();
        fs::write(nested.join(".gitignore"), "!keep.py\n").unwrap();
        for name in ["ignored.py", ".hidden.py"] {
            fs::write(root.path().join(name), b"source").unwrap();
        }
        for name in ["ignored.py", "keep.py"] {
            fs::write(nested.join(name), b"source").unwrap();
        }

        let mut settings = settings(root.path());
        settings.ignore_files.clear();
        settings.ignore_folders.clear();
        settings.respect_gitignore = true;
        assert_eq!(
            discover(&settings).unwrap(),
            vec![root.path().join(".hidden.py"), nested.join("keep.py")]
        );

        settings.paths = vec![root.path().join("ignored.py")];
        assert_eq!(
            discover(&settings).unwrap(),
            vec![root.path().join("ignored.py")]
        );
        settings.ignore_files.push("ignored.py".into());
        assert!(discover(&settings).unwrap().is_empty());

        settings.paths = vec![root.path().to_path_buf()];
        fs::write(root.path().join(".gitignore"), "[z-a]\n").unwrap();
        assert!(discover(&settings).is_err());
    }

    #[test]
    fn staged_repair_leaves_target_untouched_until_commit() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("source.py");
        fs::write(&path, b"old").unwrap();
        let snapshot = read(&path, root.path()).unwrap();
        let staged = stage(&path, &snapshot, b"new", root.path())
            .unwrap()
            .unwrap();
        barrier(&staged).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"old");
        commit(&path, &snapshot, staged, root.path()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
        assert!(
            stage(&path, &snapshot, b"new", root.path()).is_err(),
            "a stale snapshot must not stage"
        );
    }

    #[test]
    fn read_and_noop_do_not_write_and_repair_preserves_bytes_and_mode() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("source.py");
        let original = b"\xef\xbb\xbf# coding: utf-8\r\n# Copyright (C) 2024, Owner.\r\n\xff";
        let repaired = b"\xef\xbb\xbf# coding: utf-8\r\n# Copyright (C) 2024-2030, Owner.\r\n\xff";
        fs::write(&path, original).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, Permissions::from_mode(0o754)).unwrap();
        }
        let before = stamp(&fs::metadata(&path).unwrap()).unwrap();
        let snapshot = read(&path, root.path()).unwrap();
        assert!(snapshot.unsafe_reason.is_none());
        replace(&path, &snapshot, original, root.path()).unwrap();
        assert_eq!(stamp(&fs::metadata(&path).unwrap()).unwrap(), before);
        replace(&path, &snapshot, repaired, root.path()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), repaired);
        #[cfg(windows)]
        assert_eq!(
            fs::metadata(&path).unwrap().file_attributes()
                & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_TEMPORARY,
            0
        );
        #[cfg(unix)]
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o754);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn changed_content_and_same_content_replacements_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("source.py");
        fs::write(&path, b"old").unwrap();
        let original = read(&path, root.path()).unwrap();
        fs::write(&path, b"new").unwrap();
        assert!(matches!(
            replace(&path, &original, b"repair", root.path()),
            Err(RepairError::Unsafe(_))
        ));
        assert_eq!(fs::read(&path).unwrap(), b"new");
        let snapshot = read(&path, root.path()).unwrap();
        let temporary = root.path().join("replacement.py");
        fs::write(&temporary, b"new").unwrap();
        fs::rename(&temporary, &path).unwrap();
        assert!(matches!(
            replace(&path, &snapshot, b"repair", root.path()),
            Err(RepairError::Unsafe(_))
        ));
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn duplicate_snapshots_refuse_a_second_repair() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("source.py");
        fs::write(&path, b"original").unwrap();
        let mut first = read(&path, root.path()).unwrap();
        let mut second = read(&path, root.path()).unwrap();
        let mut targets = HashSet::new();
        first.claim_target(&mut targets);
        second.claim_target(&mut targets);
        assert!(first.unsafe_reason.is_none());
        assert!(matches!(
            replace(&path, &second, b"repair", root.path()),
            Err(RepairError::Unsafe(_))
        ));
        assert_eq!(fs::read(path).unwrap(), b"original");
    }

    #[test]
    fn hard_links_are_readable_but_never_repaired() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("source.py");
        let alias = root.path().join("alias.py");
        fs::write(&path, b"original").unwrap();
        fs::hard_link(&path, &alias).unwrap();
        let snapshot = read(&path, root.path()).unwrap();
        assert_eq!(snapshot.bytes, b"original");
        assert!(
            snapshot
                .unsafe_reason
                .as_ref()
                .unwrap()
                .contains("hard links")
        );
        assert!(matches!(
            replace(&path, &snapshot, b"repaired", root.path()),
            Err(RepairError::Unsafe(_))
        ));
        assert_eq!(fs::read(alias).unwrap(), b"original");
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_not_traversed_or_repaired() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        fs::create_dir(&source).unwrap();
        let target = root.path().join("target.py");
        fs::write(&target, b"original").unwrap();
        let file_link = source.join("link.py");
        symlink(&target, &file_link).unwrap();
        let directory_link = root.path().join("link");
        symlink(&source, &directory_link).unwrap();
        let mut settings = settings(root.path());
        settings.paths = vec![source.clone()];
        assert!(discover(&settings).unwrap().is_empty());
        settings.paths = vec![directory_link.clone()];
        assert!(
            discover(&settings)
                .unwrap_err()
                .contains("Refusing symlink")
        );
        settings.paths = vec![file_link.clone()];
        assert_eq!(discover(&settings).unwrap(), vec![file_link.clone()]);
        let original = read(&file_link, root.path()).unwrap();
        assert_eq!(original.bytes, b"original");
        assert!(matches!(
            replace(&file_link, &original, b"repaired", root.path()),
            Err(RepairError::Unsafe(_))
        ));
        let plain_file = source.join("plain.py");
        fs::write(&plain_file, b"original").unwrap();
        for path in [
            directory_link.join("plain.py"),
            directory_link.join("../target.py"),
        ] {
            let original = read(&path, root.path()).unwrap();
            assert!(original.unsafe_reason.unwrap().contains("parent"));
        }
        assert_eq!(fs::read(target).unwrap(), b"original");
    }
}
