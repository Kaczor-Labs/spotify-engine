//! Removes the stored login when librespot ends this process. It calls
//! `exit(1)` for an account that is not Premium (`check_catalogue`), and a
//! login that stayed would end every later start the same way. A kill, a crash
//! or a power loss runs no exit hook, so the login survives those.
use anyhow::{Result, bail};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

static LOGIN: Mutex<Option<PathBuf>> = Mutex::new(None);

extern "C" fn remove_login() {
    // Never waits: the process is ending.
    if let Ok(mut login) = LOGIN.try_lock() {
        if let Some(path) = login.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn set(login: Option<PathBuf>) {
    *LOGIN.lock().unwrap_or_else(|e| e.into_inner()) = login;
}

/// From now on an exit of the process removes `login`, until [`disarm`].
pub fn arm(login: PathBuf) -> Result<()> {
    static REGISTERED: OnceLock<bool> = OnceLock::new();
    // SAFETY: the hook is a plain function without arguments that lives as
    // long as the process.
    if !REGISTERED.get_or_init(|| unsafe { libc::atexit(remove_login) } == 0) {
        bail!("could not register the exit hook");
    }
    set(Some(login));
    Ok(())
}

/// From now on an exit of the process keeps the login.
pub fn disarm() {
    set(None);
}

/// The login an exit would remove now.
#[cfg(test)]
pub fn armed() -> Option<PathBuf> {
    LOGIN.lock().unwrap().clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    const CHILD: &str = "SPOTIFY_ENGINE_TEST_EXIT_HOOK";

    /// This test runs itself again as a process that may end.
    #[test]
    fn only_an_exit_while_armed_removes_the_login() {
        if let Some(login) = std::env::var_os(CHILD).map(PathBuf::from) {
            arm(login.clone()).unwrap();
            if login.ends_with("killed") {
                // SAFETY: raise has no memory preconditions.
                unsafe { libc::raise(libc::SIGKILL) };
            }
            if login.ends_with("disarmed") {
                disarm();
            }
            std::process::exit(1);
        }
        let root = crate::private::test_dir("exit-hook");
        for (end, stays) in [("exited", false), ("killed", true), ("disarmed", true)] {
            let login = root.join(end);
            std::fs::write(&login, "login").unwrap();
            let ended = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["only_an_exit_while_armed_removes_the_login"])
                .env(CHILD, &login)
                .output()
                .unwrap()
                .status;
            assert_eq!(ended.signal().is_some(), end == "killed", "{end}: {ended}");
            assert_eq!(ended.code().unwrap_or(1), 1, "{end}: {ended}");
            assert_eq!(login.exists(), stays, "{end}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
