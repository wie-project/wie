//! Where what WIE prepared of a program is kept between runs.
//!
//! `~/Library/Caches/WIE/translations` has one file per program, named after its
//! path, with its translated code; `images` beside it has large program files
//! laid out as in memory, and `shaders` the HLSL that Wine's compiler translated. What is in a file, and why a wrong one does no harm, is
//! the business of [`wie_cpu::vm::keep_translations`] and
//! [`wie_winapi::port::image_layout`]; this decides where they are and keeps the
//! directories from growing.

use std::hash::BuildHasher as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Bytes of all the files together. The ones used longest ago go first.
const MOST_BYTES: u64 = 1 << 30;
/// The same for compiled shaders, which are a few kilobytes each.
const MOST_SHADER_BYTES: u64 = 64 << 20;
/// A temporary file this old belongs to a process that died writing it.
const ABANDONED: Duration = Duration::from_secs(3600);

/// Start from what earlier runs of `program` translated, and add to it.
///
/// Without a home directory, or with `WIE_TRANSLATION_CACHE=0`, this run
/// translates everything itself. So does one that cannot use the directory.
pub fn keep(program: &Path) {
    if !crate::knobs::translation_cache() {
        return;
    }
    let Some(caches) = wie_winapi::port::home_library_dir("Caches") else {
        return;
    };
    let dir = caches.join("WIE").join("images");
    match std::fs::create_dir_all(&dir).and_then(|()| tidy(&dir, "image", None, MOST_BYTES)) {
        Ok(()) => wie_winapi::port::image_layout::keep_in(dir),
        Err(error) => tracing::warn!("no laid-out images in {}: {error}", dir.display()),
    }
    let dir = caches.join("WIE").join("shaders");
    match std::fs::create_dir_all(&dir).and_then(|()| tidy(&dir, "dxbc", None, MOST_SHADER_BYTES)) {
        Ok(()) => wie_winapi::port::keep_shaders_in(dir),
        Err(error) => tracing::warn!("no kept shaders in {}: {error}", dir.display()),
    }
    let dir = caches.join("WIE").join("translations");
    let path = dir.join(file_name(program));
    let kept = std::fs::create_dir_all(&dir)
        .and_then(|()| tidy(&dir, "units", Some(&path), MOST_BYTES))
        .and_then(|()| wie_cpu::vm::keep_translations(path));
    if let Err(error) = kept {
        tracing::warn!("no translation cache in {}: {error}", dir.display());
    }
}

fn file_name(program: &Path) -> String {
    let program = program.canonicalize().unwrap_or_else(|_| program.into());
    let stem = program.file_stem().unwrap_or_default().to_string_lossy();
    let hash = foldhash::quality::FixedState::default().hash_one(&program);
    format!("{stem}-{hash:016x}.units")
}

/// Mark `used` as used now, and delete what is abandoned or too much of the files
/// with this `extension`.
fn tidy(dir: &Path, extension: &str, used: Option<&Path>, most: u64) -> std::io::Result<()> {
    let now = SystemTime::now();
    if let Some(used) = used
        && let Ok(file) = std::fs::File::options().append(true).open(used)
    {
        file.set_modified(now)?;
    }
    let mut files: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(dir)?.flatten() {
        let (path, Ok(meta)) = (entry.path(), entry.metadata()) else {
            continue;
        };
        let modified = meta.modified().unwrap_or(now);
        match path.extension().and_then(|extension| extension.to_str()) {
            Some(found) if found == extension => files.push((modified, meta.len(), path)),
            Some("tmp")
                if now
                    .duration_since(modified)
                    .is_ok_and(|age| age > ABANDONED) =>
            {
                let _gone = std::fs::remove_file(path);
            }
            _ => {}
        }
    }
    files.sort_unstable();
    let mut total: u64 = files.iter().map(|(_, len, _)| len).sum();
    for (_, len, path) in files {
        if total <= most {
            break;
        }
        if used != Some(path.as_path()) {
            let _gone = std::fs::remove_file(path);
            total = total.saturating_sub(len);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_programs_of_one_name_have_two_files() {
        let (a, b) = (
            file_name(Path::new("/nowhere/a/app.exe")),
            file_name(Path::new("/nowhere/b/app.exe")),
        );
        assert_ne!(a, b);
        assert!(a.starts_with("app-") && a.ends_with(".units"));
        assert_eq!(a, file_name(Path::new("/nowhere/a/app.exe")));
    }

    #[test]
    fn tidying_deletes_the_files_used_longest_ago() {
        let dir = std::env::temp_dir().join(format!("wie-tidy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("directory");
        let file = |name: &str, age: u64| {
            let path = dir.join(name);
            std::fs::write(&path, [0; 100]).expect("write");
            let then = SystemTime::now() - Duration::from_secs(age);
            let file = std::fs::File::options().append(true).open(&path);
            file.and_then(|file| file.set_modified(then)).expect("age");
            path
        };
        let used = file("used.units", 9000);
        let old = file("old.units", 8000);
        let new = file("new.units", 10);
        let foreign = file("notes.txt", 9000);
        let (dead, live) = (file("a.1.tmp", 9000), file("a.2.tmp", 10));
        tidy(&dir, "units", Some(&used), 250).expect("tidy");
        let left = [&used, &old, &new, &foreign, &dead, &live].map(|path| path.exists());
        assert_eq!(left, [true, false, true, true, false, true]);
        std::fs::remove_dir_all(dir).expect("clean up");
    }
}
