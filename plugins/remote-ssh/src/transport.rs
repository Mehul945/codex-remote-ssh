use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

pub type Result<T> = std::result::Result<T, String>;
const OUTPUT_LIMIT: usize = 64 * 1024;
const SSH_OPTIONS: &[&str] = &[
    "-o", "BatchMode=yes",
    "-o", "ConnectionAttempts=1", "-o", "ConnectTimeout=8",
    "-o", "ControlPath=none", "-o", "ForwardAgent=no", "-o", "ForwardX11=no",
    "-o", "PermitLocalCommand=no", "-o", "RequestTTY=no", "-o", "Tunnel=no",
    "-o", "ForkAfterAuthentication=no",
];

pub struct Host {
    pub name: String,
    pub codespace_config: Option<PathBuf>,
}

fn command(program: &str) -> Command {
    let mut command = Command::new(program);
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .env("LC_ALL", "C").env_remove("SSH_ASKPASS");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    command
}

fn client(program: &str, host: &Host) -> Command {
    let mut command = command(program);
    if let Some(config) = &host.codespace_config {
        command.arg("-F").arg(config).args([
            "-o", "StrictHostKeyChecking=accept-new",
            "-o", "UserKnownHostsFile=~/.ssh/codex-codespaces-known_hosts",
        ]).env("GH_PROMPT_DISABLED", "1");
    } else {
        command.args(["-o", "StrictHostKeyChecking=yes"]);
    }
    command.args(SSH_OPTIONS);
    command
}

pub fn ssh(host: &Host, remote_command: Option<&str>) -> Command {
    let mut command = client("ssh", host);
    if let Some(remote_command) = remote_command {
        command.args(["-o", "ClearAllForwardings=yes", "-o", "RemoteCommand=none", "-o", "LogLevel=ERROR", "-T",
            &host.name, remote_command]);
    }
    command
}

struct Captured {
    text: String,
    truncated: bool,
}

fn capture(mut reader: impl Read + Send + 'static) -> Receiver<Captured> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut truncated = false;
        let mut chunk = [0; 8192];
        while let Ok(n) = reader.read(&mut chunk) {
            if n == 0 { break; }
            let kept = n.min(OUTPUT_LIMIT - bytes.len());
            bytes.extend_from_slice(&chunk[..kept]);
            truncated |= kept != n;
        }
        let _ = tx.send(Captured { text: String::from_utf8_lossy(&bytes).into_owned(), truncated });
    });
    rx
}

pub struct Output {
    pub code: Option<i32>,
    stdout: Captured,
    stderr: Captured,
    timed_out: bool,
}

impl Output {
    pub fn result(&self) -> Value {
        json!({
            "exit_code": self.code, "timed_out": self.timed_out,
            "stdout": self.stdout.text, "stderr": self.stderr.text,
            "truncated": self.stdout.truncated || self.stderr.truncated
        })
    }
}

struct ManagedChild(Child);

impl Drop for ManagedChild {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

pub fn run(mut command: Command, input: Option<&str>, seconds: u64) -> Result<Output> {
    if input.is_some() { command.stdin(Stdio::piped()); }
    let child = command.spawn().map_err(|e| format!("Could not start {:?}: {e}", command.get_program()))?;
    let mut child = ManagedChild(child);
    let stdout = capture(child.0.stdout.take().expect("stdout pipe"));
    let stderr = capture(child.0.stderr.take().expect("stderr pipe"));
    if let Some(data) = input {
        let mut stdin = child.0.stdin.take().expect("stdin pipe");
        let data = data.as_bytes().to_vec();
        thread::spawn(move || {
            let _ = stdin.write_all(&data);
        });
    }
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let (code, timed_out) = loop {
        match child.0.try_wait().map_err(|e| e.to_string())? {
            Some(status) => break (status.code(), false),
            None if Instant::now() >= deadline => {
                let _ = child.0.kill();
                let _ = child.0.wait();
                break (None, true);
            }
            None => thread::sleep(Duration::from_millis(20)),
        }
    };
    let collect = |rx: Receiver<Captured>| {
        rx.recv_timeout(Duration::from_millis(250))
            .unwrap_or(Captured { text: String::new(), truncated: true })
    };
    Ok(Output { code, timed_out, stdout: collect(stdout), stderr: collect(stderr) })
}

pub fn check_codespace(host: &Host) -> Result<()> {
    let mut config = ssh(host, None);
    config.args(["-G", &host.name]);
    let output = run(config, None, 5)?;
    if output.code == Some(0) && output.stdout.text.lines().any(|line| {
        line.strip_prefix("proxycommand ").is_some_and(|value| {
            value.split_whitespace().any(|argument| argument == "--stdio")
        })
    }) {
        return Ok(());
    }
    Err(format!("No GitHub CLI SSH proxy found for {}. Check the Host name in the generated Codespaces config.", host.name))
}

pub fn sftp(host: &Host, batch: &str, cwd: &Path) -> Result<String> {
    let mut command = client("sftp", host);
    command.current_dir(cwd)
        .args(["-o", "ClearAllForwardings=yes", "-o", "RemoteCommand=none", "-o", "LogLevel=ERROR", "-b", "-", &host.name]);
    let output = run(command, Some(batch), 12)?;
    if output.timed_out {
        return Err("SFTP timed out. Check the remote state before retrying a write.".into());
    }
    if output.code != Some(0) {
        let details = output.stderr.text.trim();
        return Err(format!("SFTP failed (exit {:?}): {details}", output.code));
    }
    let listing = output.stdout.text;
    Ok(if output.stdout.truncated { format!("{listing}\n[output truncated]") } else { listing })
}

pub struct Forward {
    child: ManagedChild,
    pub info: Value,
}

impl Forward {
    pub fn running(&mut self) -> bool {
        matches!(self.child.0.try_wait(), Ok(None))
    }

    pub fn open(id: &str, alias: &str, host: &Host, local: u16, remote: u16) -> Result<Self> {
        // Reject preconfigured forwards so the explicit local listener is the only one opened.
        let mut config = ssh(host, None);
        config.args(["-G", &host.name]);
        let output = run(config, None, 10)?;
        if output.code != Some(0) || output.stdout.truncated {
            return Err("Could not check the OpenSSH configuration for this alias".into());
        }
        if output.stdout.text.lines().any(|line| {
            matches!(line.split_whitespace().next(), Some("localforward" | "remoteforward" | "dynamicforward"))
        }) {
            return Err("Use a dedicated alias without preconfigured SSH forwards or tunnel devices".into());
        }

        let mut command = ssh(host, None);
        let mapping = format!("127.0.0.1:{local}:127.0.0.1:{remote}");
        command.stdout(Stdio::null()).args([
            "-v", "-n", "-N", "-T", "-o", "RemoteCommand=none", "-o", "ExitOnForwardFailure=yes",
            "-o", "ClearAllForwardings=no",
            "-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=3", "-L", &mapping, &host.name,
        ]);
        let mut child = ManagedChild(command.spawn().map_err(|e| format!("Could not start ssh: {e}"))?);
        let stderr = child.0.stderr.take().expect("stderr pipe");
        let (tx, rx) = mpsc::channel();
        let ready = format!("Local forwarding listening on 127.0.0.1 port {local}.");
        thread::spawn(move || {
            let mut last = String::new();
            let mut listener_reported = false;
            for line in BufReader::new(stderr).lines().map_while(std::result::Result::ok) {
                if line.contains(&ready) {
                    listener_reported = true;
                } else if listener_reported && line.contains("Entering interactive session.") {
                    let _ = tx.send(Ok(()));
                } else if !line.starts_with("debug") {
                    last = line.chars().take(1024).collect();
                }
            }
            let _ = tx.send(Err(last));
        });
        match rx.recv_timeout(Duration::from_secs(12)) {
            Ok(Ok(())) if child.0.try_wait().map_err(|e| e.to_string())?.is_none() => {
                let info = json!({
                    "id":id,"host":alias,"local_host":"127.0.0.1","local_port":local,
                    "remote_host":"127.0.0.1","remote_port":remote
                });
                Ok(Self { child, info })
            }
            Ok(Err(message)) if !message.is_empty() => Err(format!("SSH forward failed: {message}")),
            _ => Err("SSH did not confirm the local listener. Check the alias and port.".into()),
        }
    }
}
