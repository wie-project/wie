//! What `IStorageItem`, `IStorageFolder` and `IApplicationData` do to the files
//! of the bottle. A failure is the `HRESULT` the asynchronous operation ends
//! with.
//!
//! These methods act on whole folders and their caller may be wrong about a
//! path, so each starts from [`confine_guest_path`]: a drive's root and the
//! folders Windows itself comes with are refused, however they are spelled.

use crate::WinApiState;
use crate::kernel32::{
    file_attributes_for_path, finish_create_directory, finish_delete_file, finish_move_file,
};
use crate::vfs::{
    DEFAULT_SYNTHETIC_DIRS, FILE_ATTRIBUTE_DIRECTORY, confine_guest_path, create_host_file,
    guest_path_to_host, remove_tree_host,
};

/// `HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND)`.
pub(crate) const NOT_FOUND: u32 = 0x8007_0002;
/// `HRESULT_FROM_WIN32(ERROR_ACCESS_DENIED)`.
const ACCESS_DENIED: u32 = 0x8007_0005;
/// `E_INVALIDARG`.
pub(crate) const INVALID_ARGUMENT: u32 = 0x8007_0057;
/// `HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS)`.
const ALREADY_EXISTS: u32 = 0x8007_00B7;

// `NameCollisionOption`, and the first three of `CreationCollisionOption`.
const GENERATE_UNIQUE_NAME: u32 = 0;
const REPLACE_EXISTING: u32 = 1;
/// What the overloads without an option do.
pub(crate) const FAIL_IF_EXISTS: u32 = 2;
/// `CreationCollisionOption::OpenIfExists`.
const OPEN_IF_EXISTS: u32 = 3;

/// Whether something is at `path`, and whether it is a folder.
pub(crate) fn kind_at(state: &WinApiState, path: &str) -> Option<bool> {
    let attributes = file_attributes_for_path(state, path);
    (attributes != u64::from(u32::MAX))
        .then_some(attributes & u64::from(FILE_ATTRIBUTE_DIRECTORY) != 0)
}

/// `folder\name`. `name` may lead into a subfolder, and never out of `folder`.
fn child_of(folder: &str, name: &str) -> Result<String, u32> {
    let valid = name.split('\\').all(|part| {
        !matches!(part, "" | "." | "..") && !part.contains(['/', ':', '*', '?', '"', '<', '>', '|'])
    });
    if !valid {
        return Err(INVALID_ARGUMENT);
    }
    Ok(format!("{}\\{name}", folder.trim_end_matches('\\')))
}

/// `path` in its canonical form with its folder, when a program may move or
/// delete it.
fn removable(state: &WinApiState, path: &str) -> Result<(String, String), u32> {
    let path = confine_guest_path(state.volumes(), path).ok_or(NOT_FOUND)?;
    if DEFAULT_SYNTHETIC_DIRS
        .iter()
        .any(|kept| kept.eq_ignore_ascii_case(&path))
    {
        return Err(ACCESS_DENIED);
    }
    let folder = match path.rsplit_once('\\') {
        Some((folder, name)) if !name.is_empty() => folder.to_owned(),
        _ => return Err(ACCESS_DENIED),
    };
    Ok((path, folder))
}

/// The first free `name (2).ext`, `name (3).ext`, … beside `path`.
fn unique(state: &WinApiState, path: &str) -> Result<String, u32> {
    let leaf = path.rfind('\\').map_or(0, |at| at + 1);
    let dot = path[leaf..]
        .rfind('.')
        .filter(|at| *at > 0)
        .map_or(path.len(), |at| leaf + at);
    let (stem, extension) = path.split_at(dot);
    (2..10_000)
        .map(|number| format!("{stem} ({number}){extension}"))
        .find(|candidate| kind_at(state, candidate).is_none())
        .ok_or(ALREADY_EXISTS)
}

/// The answer of a `finish_*` helper of `kernel32`.
fn done(state: &WinApiState, success: u64) -> Result<(), u32> {
    if success == 0 {
        return Err(0x8007_0000 | (state.process.last_error & 0xFFFF));
    }
    Ok(())
}

/// `RenameAsync(name, collision)`: the new path.
pub(crate) fn rename(
    state: &mut WinApiState,
    path: &str,
    name: &str,
    collision: u32,
) -> Result<String, u32> {
    let (path, folder) = removable(state, path)?;
    if name.contains('\\') {
        return Err(INVALID_ARGUMENT);
    }
    let mut target = child_of(&folder, name)?;
    let is_folder = kind_at(state, &path).ok_or(NOT_FOUND)?;
    // Changing the case of a name finds the item itself.
    if !target.eq_ignore_ascii_case(&path)
        && let Some(taken_by_folder) = kind_at(state, &target)
    {
        match collision {
            GENERATE_UNIQUE_NAME => target = unique(state, &target)?,
            REPLACE_EXISTING if !is_folder && !taken_by_folder => {}
            _ => return Err(ALREADY_EXISTS),
        }
    }
    let moved = finish_move_file(state, &path, &target);
    done(state, moved)?;
    Ok(target)
}

/// `DeleteAsync()`: a folder goes with all that is in it.
///
/// shortcut: WIE has no recycle bin, so `StorageDeleteOption::Default` deletes
/// for good, like `PermanentDelete`; send it there once there is one.
pub(crate) fn delete(state: &mut WinApiState, path: &str) -> Result<(), u32> {
    let (path, _) = removable(state, path)?;
    let host = guest_path_to_host(state.volumes(), &path).ok_or(NOT_FOUND)?;
    // Of a link, the link itself goes: its target is not this item.
    let is_folder = std::fs::symlink_metadata(&host.host).is_ok_and(|found| found.is_dir());
    if is_folder {
        return remove_tree_host(&host.host).map_err(|_| ACCESS_DENIED);
    }
    let deleted = finish_delete_file(state, &path);
    done(state, deleted)
}

/// `CreateFileAsync` / `CreateFolderAsync(name, collision)`: the path made.
pub(crate) fn create(
    state: &mut WinApiState,
    folder: &str,
    name: &str,
    collision: u32,
    is_folder: bool,
) -> Result<String, u32> {
    let mut target = child_of(folder, name)?;
    if let Some(found) = kind_at(state, &target) {
        match collision {
            GENERATE_UNIQUE_NAME => target = unique(state, &target)?,
            OPEN_IF_EXISTS if found == is_folder => return Ok(target),
            REPLACE_EXISTING if found == is_folder => {
                if is_folder {
                    delete(state, &target)?;
                }
            }
            _ => return Err(ALREADY_EXISTS),
        }
    }
    if is_folder {
        let created = finish_create_directory(state, &target);
        done(state, created)?;
    } else {
        let host = guest_path_to_host(state.volumes(), &target).ok_or(NOT_FOUND)?;
        create_host_file(&host.host).map_err(|_| ACCESS_DENIED)?;
    }
    Ok(target)
}

/// A folder of `ApplicationData`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AppFolder {
    Local,
    Roaming,
    Temporary,
}

impl AppFolder {
    pub(crate) const ALL: [Self; 3] = [Self::Local, Self::Roaming, Self::Temporary];

    /// The folder an `ApplicationDataLocality` names.
    pub(crate) fn of_locality(locality: u32) -> Option<Self> {
        Self::ALL.get(usize::try_from(locality).ok()?).copied()
    }

    /// Its guest path: under `Packages`, in a folder of this program alone.
    ///
    /// Windows names that folder after the package. WIE's programs have none, so
    /// it is the program's name and a number for where it is installed: `Clear`
    /// empties these folders, and must not reach another program's.
    pub(crate) fn path(self, state: &WinApiState) -> String {
        let program = state.main_module_path().to_ascii_lowercase();
        let leaf = program.rsplit('\\').next().unwrap_or_default();
        let stem = leaf.rsplit_once('.').map_or(leaf, |(stem, _)| stem);
        // FNV-1a: the same in every run and build.
        let number = program
            .bytes()
            .fold(0xCBF2_9CE4_8422_2325_u64, |hash, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01B3)
            });
        let kind = match self {
            Self::Local => "LocalState",
            Self::Roaming => "RoamingState",
            Self::Temporary => "TempState",
        };
        format!(r"C:\Users\WIE\AppData\Local\Packages\{stem}_{number:016x}\{kind}")
    }

    /// Its guest path, once it exists.
    pub(crate) fn open(self, state: &mut WinApiState) -> Result<String, u32> {
        let path = self.path(state);
        if kind_at(state, &path).is_none() {
            let created = finish_create_directory(state, &path);
            done(state, created)?;
        }
        Ok(path)
    }

    /// Delete what is in it.
    pub(crate) fn clear(self, state: &mut WinApiState) -> Result<(), u32> {
        let path = self.path(state);
        if kind_at(state, &path).is_some() {
            delete(state, &path)?;
        }
        self.open(state).map(|_| ())
    }
}
