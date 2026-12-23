//! Opens programs, documents, folders, websites and commands on behalf of a wallpaper worker.
//!
//! Whatever is started outlives the worker and keeps the normal priority.

/// Something the user chose to open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchTarget {
    /// A program, with its arguments, or a document.
    File {
        /// Path of the file.
        path: String,
        /// Command line arguments, used only by programs.
        arguments: String,
    },
    /// A folder or an address: opened with the program the user has set for it.
    Location(String),
    /// A command line for the system shell.
    Command(String),
}

#[cfg(target_os = "linux")]
pub use linux::Launcher;
#[cfg(windows)]
pub use windows_impl::Launcher;

#[cfg(target_os = "linux")]
mod linux {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::mpsc::{Sender, channel};

    use super::LaunchTarget;
    use crate::linux::LAUNCHER_THREAD;

    /// Thread that starts programs. It exists because a lowered priority is inherited and cannot
    /// be raised again: this thread is the one that keeps the normal one.
    #[derive(Debug)]
    pub struct Launcher(Sender<LaunchTarget>);

    impl Launcher {
        /// Starts the thread. Call it before lowering the priority of the process.
        pub fn start() -> Result<Self, String> {
            let (sender, requests) = channel();
            std::thread::Builder::new()
                .name(LAUNCHER_THREAD.into())
                .spawn(move || {
                    while let Ok(target) = requests.recv() {
                        if let Err(err) = open(&target) {
                            eprintln!("Shortcut not opened: {err}");
                        }
                    }
                })
                .map_err(|err| format!("cannot start the launcher thread: {err}"))?;
            Ok(Self(sender))
        }

        /// Opens `target` without waiting for it.
        pub fn open(&self, target: LaunchTarget) {
            let _ = self.0.send(target);
        }
    }

    fn open(target: &LaunchTarget) -> Result<(), String> {
        let mut command = detached_command(target)?;
        let status = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|err| format!("cannot run setsid: {err}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("setsid ended with {status}"))
        }
    }

    /// `setsid --fork` gives the program its own session and hands it over to the session
    /// manager, so it is not stopped together with the wallpaper.
    fn detached_command(target: &LaunchTarget) -> Result<Command, String> {
        let mut command = Command::new("setsid");
        command.arg("--fork");
        if let Some(home) = std::env::home_dir().filter(|home| home.is_dir()) {
            command.current_dir(home);
        }
        match target {
            LaunchTarget::File { path, arguments } => {
                let path = expand_home(path);
                if !path.is_file() {
                    return Err(format!("{} is not a file", path.display()));
                }
                if path.extension().is_some_and(|ext| ext == "desktop") {
                    command.args(["gio", "launch"]).arg(path);
                } else if is_program(&path) {
                    if let Some(folder) = path.parent() {
                        command.current_dir(folder);
                    }
                    command.arg(&path).args(split_arguments(arguments));
                } else {
                    command.arg("xdg-open").arg(path);
                }
            }
            LaunchTarget::Location(location) => {
                command.arg("xdg-open").arg(expand_home(location));
            }
            LaunchTarget::Command(line) => {
                command.args(["sh", "-c", line]);
            }
        }
        Ok(command)
    }

    fn expand_home(path: &str) -> PathBuf {
        path.strip_prefix("~/")
            .and_then(|rest| Some(std::env::home_dir()?.join(rest)))
            .unwrap_or_else(|| PathBuf::from(path))
    }

    /// Executable bit plus contents: on NTFS and FAT drives every file has the bit.
    fn is_program(path: &Path) -> bool {
        let executable = path
            .metadata()
            .is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0);
        let mut start = [0_u8; 4];
        executable
            && std::fs::File::open(path)
                .and_then(|mut file| file.read(&mut start))
                .is_ok_and(|_| start == *b"\x7fELF" || start.starts_with(b"#!"))
    }

    /// Splits arguments like a shell: spaces separate, quotes and backslashes protect.
    fn split_arguments(line: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut current: Option<String> = None;
        let mut quote = None;
        let mut chars = line.chars();
        while let Some(ch) = chars.next() {
            match (quote, ch) {
                (Some(open), _) if ch == open => quote = None,
                (None, '\'' | '"') => {
                    quote = Some(ch);
                    current.get_or_insert_default();
                }
                (None | Some('"'), '\\') => {
                    current.get_or_insert_default().extend(chars.next());
                }
                (None, _) if ch.is_whitespace() => out.extend(current.take()),
                _ => current.get_or_insert_default().push(ch),
            }
        }
        out.extend(current);
        out
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn arguments_of(target: &LaunchTarget) -> Vec<String> {
            detached_command(target)
                .expect("command")
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect()
        }

        fn file(path: &Path, arguments: &str) -> LaunchTarget {
            LaunchTarget::File {
                path: path.to_string_lossy().into_owned(),
                arguments: arguments.into(),
            }
        }

        #[test]
        fn arguments_are_split_like_a_shell_does() {
            assert_eq!(
                split_arguments(r#"--a  "b c" 'd "e' f\ g '' x"y"z"#),
                ["--a", "b c", "d \"e", "f g", "", "xyz"]
            );
            assert!(split_arguments("  ").is_empty());
        }

        #[test]
        fn programs_run_and_other_files_open_with_their_program() {
            let dir = std::env::temp_dir().join(format!("frame-launch-{}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("dir");
            let write = |name: &str, contents: &str| {
                let path = dir.join(name);
                std::fs::write(&path, contents).expect("write");
                std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).expect("mode");
                path
            };
            let script = write("run", "#!/bin/sh\n");
            let photo = write("photo.jpg", "not a program");
            let entry = write("app.desktop", "[Desktop Entry]\n");
            let text = |path: &Path| path.to_string_lossy().into_owned();

            assert_eq!(
                arguments_of(&file(&script, "-x 1")),
                ["--fork", &text(&script), "-x", "1"]
            );
            assert_eq!(
                arguments_of(&file(&photo, "-x")),
                ["--fork", "xdg-open", &text(&photo)]
            );
            assert_eq!(
                arguments_of(&file(&entry, "")),
                ["--fork", "gio", "launch", &text(&entry)]
            );
            assert!(detached_command(&file(&dir.join("missing"), "")).is_err());
            std::fs::remove_dir_all(&dir).expect("clean");
        }

        #[test]
        fn commands_run_in_the_background() {
            let mark =
                std::env::temp_dir().join(format!("frame-launch-ran-{}", std::process::id()));
            let launcher = Launcher::start().expect("launcher");
            launcher.open(LaunchTarget::Command(format!("touch '{}'", mark.display())));
            let ran = (0..100).any(|_| {
                std::thread::sleep(std::time::Duration::from_millis(50));
                mark.exists()
            });
            assert!(ran);
            std::fs::remove_file(&mark).expect("clean");
        }
    }
}

#[cfg(windows)]
mod windows_impl {
    use std::os::windows::process::CommandExt;

    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::PCWSTR;

    use super::LaunchTarget;

    const NORMAL_PRIORITY_CLASS: u32 = 0x20;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    /// Starts programs through the Windows shell.
    #[derive(Debug)]
    pub struct Launcher;

    impl Launcher {
        /// Returns a launcher. It cannot fail on Windows.
        pub const fn start() -> Result<Self, String> {
            Ok(Self)
        }

        /// Opens `target` without waiting for it.
        pub fn open(&self, target: LaunchTarget) {
            std::thread::spawn(move || {
                let result = match &target {
                    LaunchTarget::File { path, arguments } => shell_open(path, arguments),
                    LaunchTarget::Location(location) => shell_open(location, ""),
                    LaunchTarget::Command(line) => std::process::Command::new("cmd")
                        .arg("/C")
                        .raw_arg(line)
                        .creation_flags(NORMAL_PRIORITY_CLASS | CREATE_NO_WINDOW)
                        .spawn()
                        .map(drop)
                        .map_err(|err| format!("cannot run cmd: {err}")),
                };
                if let Err(err) = result {
                    eprintln!("Shortcut not opened: {err}");
                }
            });
        }
    }

    fn shell_open(target: &str, arguments: &str) -> Result<(), String> {
        let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain([0]).collect() };
        let verb = wide("open");
        let file = wide(target);
        let parameters = wide(arguments);
        let folder = std::path::Path::new(target)
            .parent()
            .filter(|folder| folder.is_dir())
            .map(|folder| wide(&folder.to_string_lossy()));
        // SAFETY: every pointer is a NUL-terminated UTF-16 buffer that outlives the call, or null.
        let code = unsafe {
            ShellExecuteW(
                None,
                PCWSTR::from_raw(verb.as_ptr()),
                PCWSTR::from_raw(file.as_ptr()),
                PCWSTR::from_raw(parameters.as_ptr()),
                folder
                    .as_ref()
                    .map_or(PCWSTR::null(), |folder| PCWSTR::from_raw(folder.as_ptr())),
                SW_SHOWNORMAL,
            )
            .0 as isize
        };
        if code <= 32 {
            return Err(format!("ShellExecuteW failed (code={code})"));
        }
        Ok(())
    }
}
