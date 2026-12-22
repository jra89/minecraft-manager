//! Showing a folder in the platform file manager (Explorer on Windows,
//! Finder on macOS, the desktop's default via `xdg-open` elsewhere).
//!
//! Used by the "Open Installation Folder" / "Open folder" buttons and the
//! LLM's `open_installation_folder` tool.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A pluggable "show this folder" function — production uses
/// [`open_in_file_manager`]; tests swap in a recorder so nothing pops up.
pub type FolderOpener = Arc<dyn Fn(&Path) -> io::Result<()> + Send + Sync>;

/// The production [`FolderOpener`].
pub fn system_folder_opener() -> FolderOpener {
    Arc::new(open_in_file_manager)
}

/// The path handed to the file manager: absolute (a relative data dir
/// would otherwise resolve against the file manager's own working
/// directory) and without Windows' `\\?\` verbatim prefix, which Explorer
/// does not understand (it silently opens "Documents" instead).
pub fn display_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    strip_verbatim(&absolute)
}

/// `\\?\C:\x` → `C:\x`, `\\?\UNC\server\share` → `\\server\share`; other
/// paths unchanged.
fn strip_verbatim(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

/// Open `path` (a directory) in the platform file manager.
///
/// Fails when the folder does not exist or the file manager cannot be
/// started. Returns as soon as the file manager process has been spawned;
/// it is reaped on a background thread so no zombie is left behind.
pub fn open_in_file_manager(path: &Path) -> io::Result<()> {
    let path = display_path(path);
    if !path.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("folder {} does not exist", path.display()),
        ));
    }

    #[cfg(windows)]
    let (program, mut command) = {
        let mut c = std::process::Command::new("explorer.exe");
        c.arg(&path);
        ("explorer.exe", c)
    };
    #[cfg(target_os = "macos")]
    let (program, mut command) = {
        let mut c = std::process::Command::new("open");
        c.arg(&path);
        ("open", c)
    };
    #[cfg(not(any(windows, target_os = "macos")))]
    let (program, mut command) = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(&path);
        ("xdg-open", c)
    };

    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut child = command.spawn().map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{program} was not found — open {} manually", path.display()),
            )
        } else {
            io::Error::new(err.kind(), format!("could not start {program}: {err}"))
        }
    })?;
    // Explorer/xdg-open usually exit right away; waiting on a thread keeps
    // the UI responsive and reaps the process.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Ask the user for a folder with the platform's native folder dialog.
///
/// Blocks until the dialog closes — call it from a background thread.
/// `Ok(None)` = the user cancelled. Windows uses the .NET folder browser
/// through PowerShell (always present), macOS `osascript`, Linux
/// `zenity` or `kdialog` (an error when neither is installed — the user
/// can still paste a path).
pub fn pick_folder(title: &str) -> io::Result<Option<PathBuf>> {
    let attempts: Vec<std::process::Command> = folder_dialog_commands(title);
    let mut last_err = io::Error::new(io::ErrorKind::NotFound, "no folder dialog available");
    for mut command in attempts {
        command
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        match command.output() {
            Ok(output) => {
                let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if !output.status.success() || text.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(PathBuf::from(text)));
            }
            Err(err) => last_err = err,
        }
    }
    Err(io::Error::new(
        last_err.kind(),
        format!("no folder dialog available ({last_err}) — paste the folder path instead"),
    ))
}

fn folder_dialog_commands(title: &str) -> Vec<std::process::Command> {
    let mut commands = Vec::new();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let title = title.replace('\'', "''");
        let script = format!(
            "Add-Type -AssemblyName System.Windows.Forms; \
             $owner = New-Object System.Windows.Forms.Form -Property @{{TopMost=$true}}; \
             $d = New-Object System.Windows.Forms.FolderBrowserDialog; \
             $d.Description = '{title}'; $d.ShowNewFolderButton = $false; \
             if ($d.ShowDialog($owner) -eq 'OK') {{ [Console]::OutputEncoding = [Text.Encoding]::UTF8; $d.SelectedPath }}"
        );
        let mut c = std::process::Command::new("powershell.exe");
        c.args(["-NoProfile", "-NonInteractive", "-STA", "-Command", &script])
            .creation_flags(CREATE_NO_WINDOW);
        commands.push(c);
    }
    #[cfg(target_os = "macos")]
    {
        let title = title.replace('"', "'");
        let mut c = std::process::Command::new("osascript");
        c.args([
            "-e",
            &format!("POSIX path of (choose folder with prompt \"{title}\")"),
        ]);
        commands.push(c);
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let mut zenity = std::process::Command::new("zenity");
        zenity.args(["--file-selection", "--directory", "--title", title]);
        commands.push(zenity);
        let mut kdialog = std::process::Command::new("kdialog");
        kdialog.args(["--getexistingdirectory", ".", "--title", title]);
        commands.push(kdialog);
    }
    commands
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_windows_verbatim_prefixes() {
        assert_eq!(
            strip_verbatim(Path::new(r"\\?\C:\Users\me\MCManager")),
            PathBuf::from(r"C:\Users\me\MCManager")
        );
        assert_eq!(
            strip_verbatim(Path::new(r"\\?\UNC\server\share\x")),
            PathBuf::from(r"\\server\share\x")
        );
        assert_eq!(
            strip_verbatim(Path::new("/home/me/data")),
            PathBuf::from("/home/me/data")
        );
    }

    #[test]
    fn display_path_is_absolute() {
        assert!(display_path(Path::new("data/installations/x")).is_absolute());
        #[cfg(unix)]
        assert_eq!(
            display_path(Path::new("/abs/dir")),
            PathBuf::from("/abs/dir")
        );
    }

    #[test]
    fn missing_folder_is_an_error_and_spawns_nothing() {
        let missing = std::env::temp_dir().join(format!(
            "mc-manager-file-manager-missing-{}",
            std::process::id()
        ));
        let err = open_in_file_manager(&missing).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(err.to_string().contains("does not exist"), "{err}");
    }
}
