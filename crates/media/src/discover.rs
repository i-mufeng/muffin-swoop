//! Finds an FFmpeg the user already installed. Nothing is downloaded or run.
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

const EXECUTABLE: &str = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };

/// The first existing FFmpeg executable: next to this program, on `PATH`, then
/// the places package managers and manual installs put it. A desktop program
/// started from the shell or a launcher does not always inherit the `PATH` a
/// terminal has, so those locations are checked explicitly.
pub fn discover_ffmpeg() -> Option<PathBuf> {
    let program = std::env::current_exe().ok();
    candidates(|name| std::env::var_os(name), program.as_deref().and_then(Path::parent))
        .into_iter()
        .find(|candidate| candidate.is_file())
}

/// Candidate locations in priority order, whether or not they exist.
fn candidates(variable: impl Fn(&str) -> Option<OsString>, program_dir: Option<&Path>) -> Vec<PathBuf> {
    let directory = |name: &str| variable(name).filter(|value| !value.is_empty()).map(PathBuf::from);
    let mut directories = Vec::new();
    if let Some(program_dir) = program_dir {
        directories.extend([program_dir.to_owned(), program_dir.join("ffmpeg").join("bin")]);
    }
    if let Some(path) = variable("PATH") {
        // A relative entry would resolve against whatever the working directory is.
        directories.extend(std::env::split_paths(&path).filter(|entry| entry.is_absolute()));
    }
    if cfg!(windows) {
        // Any local account can create folders in %ProgramData% and at the
        // drive root, so a default location there that is not installed would
        // run another user's program. Only the current user's profile, Program
        // Files and package-manager roots the environment names are searched;
        // global installs elsewhere are found through PATH.
        let local = directory("LOCALAPPDATA");
        let profile = directory("USERPROFILE");
        directories.extend(local.as_ref().map(|local| local.join("Microsoft").join("WinGet").join("Links")));
        directories.extend(directory("SCOOP").or(profile.map(|home| home.join("scoop"))).map(|scoop| scoop.join("shims")));
        for root in [directory("ProgramFiles"), directory("ProgramFiles(x86)"), local.map(|local| local.join("Programs"))]
            .into_iter()
            .flatten()
        {
            directories.push(root.join("ffmpeg").join("bin"));
        }
        directories.extend(directory("SCOOP_GLOBAL").map(|scoop| scoop.join("shims")));
        directories.extend(directory("ChocolateyInstall").map(|root| root.join("bin")));
    } else {
        directories.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/snap/bin"].map(PathBuf::from));
    }
    let mut seen = std::collections::HashSet::new();
    directories.into_iter().map(|directory| directory.join(EXECUTABLE)).filter(|path| seen.insert(path.clone())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup<'a>(values: &'a [(&'a str, OsString)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| values.iter().find(|(key, _)| *key == name).map(|(_, value)| value.clone())
    }

    #[test]
    fn program_directory_comes_first_then_absolute_path_entries_without_duplicates() {
        let root = tempfile::tempdir().unwrap();
        let (program, tools) = (root.path().join("app"), root.path().join("tools"));
        let path = std::env::join_paths([tools.clone(), PathBuf::from("relative"), tools.clone(), program.clone()]).unwrap();
        let found = candidates(lookup(&[("PATH", path)]), Some(&program));
        assert_eq!(found[..3], [
            program.join(EXECUTABLE),
            program.join("ffmpeg").join("bin").join(EXECUTABLE),
            tools.join(EXECUTABLE)
        ]);
        assert!(found.iter().all(|candidate| candidate.is_absolute()), "{found:?}");
        assert_eq!(found.iter().filter(|candidate| **candidate == tools.join(EXECUTABLE)).count(), 1);
        assert_eq!(found.iter().filter(|candidate| **candidate == program.join(EXECUTABLE)).count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn windows_package_manager_and_manual_install_locations_are_searched_in_order() {
        let variables = [
            ("LOCALAPPDATA", OsString::from(r"C:\Users\me\AppData\Local")),
            ("USERPROFILE", OsString::from(r"C:\Users\me")),
            ("ProgramData", OsString::from(r"C:\ProgramData")),
            ("ProgramFiles", OsString::from(r"C:\Program Files")),
            ("ProgramFiles(x86)", OsString::from(r"C:\Program Files (x86)")),
            ("SystemDrive", OsString::from("C:")),
        ];
        // Locations any local account can create (%ProgramData%, the drive
        // root) are never guessed.
        let found = candidates(lookup(&variables), None);
        assert_eq!(found, [
            r"C:\Users\me\AppData\Local\Microsoft\WinGet\Links\ffmpeg.exe",
            r"C:\Users\me\scoop\shims\ffmpeg.exe",
            r"C:\Program Files\ffmpeg\bin\ffmpeg.exe",
            r"C:\Program Files (x86)\ffmpeg\bin\ffmpeg.exe",
            r"C:\Users\me\AppData\Local\Programs\ffmpeg\bin\ffmpeg.exe",
        ]
        .map(PathBuf::from));
        // An explicit Scoop root replaces the default one; global package
        // managers are searched only where the environment names them, after
        // Program Files.
        let mut relocated = variables.to_vec();
        relocated.extend([
            ("SCOOP", OsString::from(r"D:\scoop")),
            ("SCOOP_GLOBAL", OsString::from(r"C:\ProgramData\scoop")),
            ("ChocolateyInstall", OsString::from(r"C:\ProgramData\chocolatey")),
        ]);
        let found = candidates(lookup(&relocated), None);
        assert_eq!(found, [
            r"C:\Users\me\AppData\Local\Microsoft\WinGet\Links\ffmpeg.exe",
            r"D:\scoop\shims\ffmpeg.exe",
            r"C:\Program Files\ffmpeg\bin\ffmpeg.exe",
            r"C:\Program Files (x86)\ffmpeg\bin\ffmpeg.exe",
            r"C:\Users\me\AppData\Local\Programs\ffmpeg\bin\ffmpeg.exe",
            r"C:\ProgramData\scoop\shims\ffmpeg.exe",
            r"C:\ProgramData\chocolatey\bin\ffmpeg.exe",
        ]
        .map(PathBuf::from));
        // Nothing is guessed when the environment says nothing.
        assert!(candidates(lookup(&[]), None).is_empty());
    }

    #[test]
    fn only_an_existing_file_is_reported() {
        let root = tempfile::tempdir().unwrap();
        // System-wide locations may hold a real FFmpeg; only this directory is under test.
        let first = || {
            candidates(lookup(&[]), Some(root.path()))
                .into_iter()
                .filter(|candidate| candidate.starts_with(root.path()))
                .find(|candidate| candidate.is_file())
        };
        assert_eq!(first(), None);
        std::fs::create_dir_all(root.path().join("ffmpeg").join("bin")).unwrap();
        let installed = root.path().join("ffmpeg").join("bin").join(EXECUTABLE);
        std::fs::write(&installed, b"").unwrap();
        assert_eq!(first(), Some(installed));
    }
}
