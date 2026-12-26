//! Replacing a file without ever leaving a half-written one behind.

use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Where a test keeps app data, instead of the folders of the person who runs
/// it. `None` in the app. Cargo puts tests, and only them, in `deps` with a
/// hash in the name; an environment variable would need setting in each one.
pub fn test_data_dir() -> Option<PathBuf> {
    test_data_dir_of(&std::env::current_exe().ok()?)
}

fn test_data_dir_of(exe: &Path) -> Option<PathBuf> {
    let deps = exe.parent().filter(|dir| dir.ends_with("deps"))?;
    let (_, hash) = exe.file_stem()?.to_str()?.rsplit_once('-')?;
    let is_test = hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit());
    is_test.then(|| deps.with_file_name("test-data"))
}

/// Write `bytes` to a new file beside `path`, then rename it into place.
/// After a failure or a power cut, `path` holds its old or its new content.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    // A rename could replace a file that the user protected.
    if fs::metadata(path).is_ok_and(|m| m.permissions().readonly()) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "the file is read-only",
        ));
    }
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "missing file name"))?
        .to_string_lossy();
    let (stage, mut file) = loop {
        let stage = path.with_file_name(format!(
            ".{name}.{}.{}.tmp",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        match OpenOptions::new().create_new(true).write(true).open(&stage) {
            Ok(file) => break (stage, file),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let wrote = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let result = wrote.and_then(|()| fs::rename(&stage, path));
    if result.is_err() {
        let _ = fs::remove_file(stage);
    }
    result
}

/// [`write_atomic`] for a value kept as readable JSON.
pub fn write_json_atomic<T: serde::Serialize + ?Sized>(path: &Path, value: &T) -> io::Result<()> {
    write_atomic(path, &serde_json::to_vec_pretty(value)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_tests_get_a_test_data_folder() {
        // This is a test. If cargo moves test programs, this must fail, or
        // tests write to the app folder of the person who runs them again.
        assert!(test_data_dir().is_some());
        let dir = |exe: &str| test_data_dir_of(Path::new(exe));
        let data = Some(PathBuf::from("target/debug/test-data"));
        assert_eq!(dir("target/debug/deps/agent-0123456789abcdef.exe"), data);
        assert_eq!(dir("target/debug/rt-app.exe"), None);
        assert_eq!(dir("target/debug/rt-app-0123456789abcdef.exe"), None);
        assert_eq!(dir("deps/rt-app.exe"), None);
    }

    #[test]
    fn replaces_whole_files_and_leaves_no_stage_behind() {
        let dir = std::env::temp_dir().join(format!("rlt-fsutil-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let names = || {
            let mut names: Vec<_> = fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        let path = dir.join("a.json");
        write_atomic(&path, b"a long first version").unwrap();
        write_json_atomic(&path, &[1]).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "[\n  1\n]");
        assert_eq!(names(), ["a.json"]);

        // a target that cannot be replaced keeps its content
        let blocked = dir.join("folder");
        fs::create_dir_all(blocked.join("kept")).unwrap();
        assert!(write_atomic(&blocked, b"x").is_err());
        let mut locked = fs::metadata(&path).unwrap().permissions();
        locked.set_readonly(true);
        fs::set_permissions(&path, locked.clone()).unwrap();
        assert!(write_atomic(&path, b"x").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "[\n  1\n]");
        assert_eq!(names(), ["a.json", "folder"]);
        #[allow(clippy::permissions_set_readonly_false)]
        locked.set_readonly(false);
        fs::set_permissions(&path, locked).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }
}
