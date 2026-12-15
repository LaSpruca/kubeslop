//! What the user's shell would have told us, had we been started from one.

use std::{
    env,
    ffi::OsString,
    io::Read as _,
    os::unix::ffi::OsStringExt as _,
    path::Path,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

/// Separates the variables from whatever the shell prints while starting.
const MARKER: &str = "kubeslop-environment";
/// A shell that takes longer is probably waiting for somebody to type.
const PATIENCE: Duration = Duration::from_secs(5);

/// Applications started from a dock or a menu don't get what shell profiles set up, such as the
/// `PATH` that sign-in helpers like `gke-gcloud-auth-plugin` are found on, or `KUBECONFIG`.
///
/// Must be called before any other thread starts.
pub fn load_from_login_shell() {
    // A Flatpak doesn't get them from a terminal either.
    let sandboxed = Path::new("/.flatpak-info").exists();
    if !sandboxed && env::var_os("TERM").is_some() {
        return;
    }
    let Some(variables) = ask_shell(sandboxed) else {
        log::warn!("could not read the environment of the login shell");
        return;
    };
    for (name, value) in variables {
        let name = match name.to_str() {
            // The shell's own business.
            Some("PWD" | "OLDPWD" | "SHLVL" | "_" | "TERM") | None => continue,
            // Programs outside the sandbox are only of use to what runs there.
            Some("PATH") if sandboxed => services::HOST_PATH,
            Some("PATH") => "PATH",
            Some(name) if env::var_os(name).is_some() => continue,
            Some(name) if sandboxed && name != "KUBECONFIG" => continue,
            Some(name) => name,
        };
        // SAFETY: nothing else runs yet that could be reading the environment.
        unsafe { env::set_var(name, value) };
    }
}

fn ask_shell(sandboxed: bool) -> Option<Vec<(OsString, OsString)>> {
    let print = format!("printf {MARKER}; /usr/bin/env -0");
    let mut command = if sandboxed {
        let mut command = Command::new("flatpak-spawn");
        let shell = "exec \"${SHELL:-/bin/sh}\" -l -i -c \"$0\"";
        command.args(["--host", "/bin/sh", "-c", shell, &print]);
        command
    } else {
        let shell = env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into());
        let mut command = Command::new(shell);
        command.args(["-l", "-i", "-c", &print]);
        command
    };
    let mut shell = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut output = shell.stdout.take()?;
    let (sender, receiver) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut printed = Vec::new();
        let read = output.read_to_end(&mut printed);
        sender.send(read.map(|_| printed)).ok();
    });
    let Ok(printed) = receiver.recv_timeout(PATIENCE) else {
        shell.kill().ok();
        shell.wait().ok();
        return None;
    };
    reader.join().ok();
    shell.wait().ok();
    parse(&printed.ok()?)
}

fn parse(printed: &[u8]) -> Option<Vec<(OsString, OsString)>> {
    let marker = MARKER.as_bytes();
    let start = printed
        .windows(marker.len())
        .rposition(|window| window == marker)?;
    let variables = printed[start + marker.len()..]
        .split(|byte| *byte == 0)
        .filter_map(|variable| {
            let equals = variable.iter().position(|byte| *byte == b'=')?;
            let (name, value) = variable.split_at(equals);
            let value = value[1..].to_vec();
            Some((OsString::from_vec(name.to_vec()), OsString::from_vec(value)))
        })
        .collect::<Vec<_>>();
    (!variables.is_empty()).then_some(variables)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_variables_after_whatever_the_shell_says() {
        let printed = b"Welcome!\nA=no\0kubeslop-environmentPATH=/opt/bin:/bin\0NOTE=a=b\nc\0";
        let expected = [("PATH", "/opt/bin:/bin"), ("NOTE", "a=b\nc")]
            .map(|(name, value)| (name.into(), value.into()));
        assert_eq!(parse(printed), Some(expected.to_vec()));
        assert_eq!(parse(b"Welcome!"), None);
        assert_eq!(parse(b"kubeslop-environment"), None);
    }
}
