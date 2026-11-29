mod transport;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use transport::{run, Forward, Host, Result};

const TEXT_LIMIT: usize = 128 * 1024;

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new() -> Result<Self> {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?;
        let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("codex-ssh-{}-{:x}-{serial:x}", std::process::id(), now.as_nanos()));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&path).map_err(|e| format!("Creating temporary SFTP directory: {e}"))?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        for name in ["download", "upload"] {
            let _ = fs::remove_file(self.0.join(name));
        }
        let _ = fs::remove_dir(&self.0);
    }
}

fn required<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args[key].as_str().ok_or_else(|| format!("{key} must be a string"))
}

fn alias_valid(alias: &str) -> bool {
    !alias.starts_with('-')
        && (1..=128).contains(&alias.len())
        && alias.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}

fn ssh_home() -> Result<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(|home| PathBuf::from(home).join(".ssh"))
        .ok_or_else(|| "Cannot locate the OpenSSH profile directory".into())
}

fn hosts() -> Result<BTreeMap<String, Host>> {
    let path = std::env::var_os("REMOTE_SSH_HOSTS_FILE").map(PathBuf::from).or_else(|| {
        ssh_home().ok().map(|home| home.join("codex-remote-ssh.json"))
    }).ok_or("Cannot locate the OpenSSH profile directory")?;
    let data = fs::read_to_string(&path)
        .map_err(|e| format!("Set up {} with your SSH and Codespaces targets: {e}", path.display()))?;
    let data: Value = serde_json::from_str(data.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("Invalid host list: {e}"))?;
    parse_hosts(data)
}

fn parse_hosts(data: Value) -> Result<BTreeMap<String, Host>> {
    let (ssh, codespaces) = match data {
        Value::Array(_) => (data, json!({})),
        Value::Object(mut fields) => {
            let ssh = fields.remove("ssh").unwrap_or_else(|| json!([]));
            let codespaces = fields.remove("codespaces").unwrap_or_else(|| json!({}));
            if !fields.is_empty() { return Err("Use only 'ssh' and 'codespaces' in the host list".into()); }
            (ssh, codespaces)
        }
        _ => return Err("Expected an SSH alias array or an object with 'ssh' and 'codespaces'".into()),
    };
    let ssh: Vec<String> = serde_json::from_value(ssh).map_err(|e| format!("Invalid SSH aliases: {e}"))?;
    let codespaces: BTreeMap<String, String> = serde_json::from_value(codespaces)
        .map_err(|e| format!("Invalid Codespaces aliases: {e}"))?;
    let mut hosts = BTreeMap::new();
    let valid = |alias: &str| {
        if alias_valid(alias) { Ok(()) } else {
            Err("Aliases may contain only letters, numbers, dots, hyphens, and underscores")
        }
    };
    for alias in ssh {
        valid(&alias)?;
        hosts.insert(alias.clone(), Host { name: alias, codespace_config: None });
    }
    if !codespaces.is_empty() {
        let config = match std::env::var_os("REMOTE_SSH_CODESPACES_CONFIG") {
            Some(path) => PathBuf::from(path),
            None => ssh_home()?.join("codex-codespaces.ssh"),
        };
        if !config.is_absolute() {
            return Err("REMOTE_SSH_CODESPACES_CONFIG must be an absolute path".into());
        }
        for (alias, name) in codespaces {
            valid(&alias)?;
            valid(&name)?;
            if hosts.insert(alias.clone(), Host { name, codespace_config: Some(config.clone()) }).is_some() {
                return Err(format!("Alias {alias} is configured for both SSH and Codespaces"));
            }
        }
    }
    Ok(hosts)
}

fn path(args: &Value) -> Result<&str> {
    let path = required(args, "path")?;
    if !path.starts_with('/') || path.len() > 4096
        || path.chars().any(|c| c.is_control() || "\\\"*?[]".contains(c))
        || path.split('/').any(|part| part == "..")
    {
        return Err("Use an absolute POSIX path without '..', control characters, quotes, backslashes, or glob characters".into());
    }
    Ok(path)
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn hash(data: &str) -> String {
    format!("{:x}", Sha256::digest(data.as_bytes()))
}

fn read_text(host: &Host, path: &str, scratch: &ScratchDir) -> Result<String> {
    transport::sftp(host, &format!("get \"{path}\" download\n"), scratch.path())?;
    let local = scratch.path().join("download");
    let metadata = fs::metadata(&local).map_err(|e| e.to_string())?;
    if metadata.len() > TEXT_LIMIT as u64 {
        return Err(format!("File exceeds the {TEXT_LIMIT}-byte text editing limit"));
    }
    fs::read_to_string(local).map_err(|e| format!("Reading downloaded UTF-8 text: {e}"))
}

fn file_mode(listing: &str) -> Result<u32> {
    let mode = listing.lines().find_map(|line| {
        let word = line.split_whitespace().next()?;
        if word.len() < 10 { return None; }
        let bytes = word.as_bytes();
        (bytes[0] == b'-' && bytes[1..10].iter().all(|c| b"rwx-".contains(c)))
            .then_some(&bytes[1..10])
    }).ok_or("The target must be a regular file with standard POSIX permissions")?;
    let mut value = 0;
    for bit in mode {
        value = (value << 1) | u32::from(*bit != b'-');
    }
    Ok(value)
}

fn write_text(host: &Host, path: &str, text: &str, scratch: &ScratchDir, create: bool) -> Result<Value> {
    if text.len() > TEXT_LIMIT {
        return Err(format!("Content exceeds the {TEXT_LIMIT}-byte text editing limit"));
    }
    let mode = if create { 0o600 } else {
        let listing = transport::sftp(host, &format!("ls -l \"{path}\"\n"), scratch.path())?;
        file_mode(&listing)?
    };
    let (parent, name) = path.rsplit_once('/').ok_or("Expected an absolute file path")?;
    if name.is_empty() || name == "." {
        return Err("Expected a file path".into());
    }
    let suffix = scratch.path().file_name().and_then(|s| s.to_str()).ok_or("Invalid temporary name")?;
    let staging = format!("{parent}/.codex-upload-{suffix}");
    let remote = format!("{staging}/upload");
    fs::write(scratch.path().join("upload"), text).map_err(|e| e.to_string())?;
    let publish = if create {
        // The OpenSSH hardlink extension creates a new name and refuses to overwrite.
        format!("ln \"{remote}\" \"{path}\"\n-rm \"{remote}\"\n")
    } else {
        format!("rename \"{remote}\" \"{path}\"\n")
    };
    let batch = format!("mkdir \"{staging}\"\nchmod 0700 \"{staging}\"\nput upload \"{remote}\"\nchmod {mode:04o} \"{remote}\"\n{publish}-rmdir \"{staging}\"\n");
    if let Err(error) = transport::sftp(host, &batch, scratch.path()) {
        let _ = transport::sftp(host, &format!("-rm \"{remote}\"\n-rmdir \"{staging}\"\n"), scratch.path());
        return Err(error);
    }
    Ok(json!({"path":path,"bytes":text.len(),"sha256":hash(text)}))
}

fn port(args: &Value, key: &str) -> Result<u16> {
    args[key].as_u64().and_then(|p| u16::try_from(p).ok()).filter(|p| *p != 0)
        .ok_or_else(|| format!("{key} must be between 1 and 65535"))
}

#[derive(Default)]
struct Server {
    forwards: BTreeMap<String, Forward>,
    next_id: u64,
}

impl Server {
    fn call(&mut self, name: &str, args: &Value) -> Result<Value> {
        if name == "ssh_hosts" {
            let hosts = hosts()?;
            let codespaces: BTreeMap<_, _> = hosts.iter()
                .filter(|(_, host)| host.codespace_config.is_some())
                .map(|(alias, host)| (alias, &host.name)).collect();
            let aliases: Vec<_> = hosts.keys().collect();
            return Ok(if codespaces.is_empty() { json!({"hosts": aliases}) }
                else { json!({"hosts": aliases, "codespaces": codespaces}) });
        }
        if name == "forward_list" || name == "forward_close" {
            self.forwards.retain(|_, forward| forward.running());
            if name == "forward_list" {
                return Ok(json!(self.forwards.values().map(|f| &f.info).collect::<Vec<_>>()));
            }
            let id = required(args, "id")?;
            return Ok(json!({"id":id,"closed":self.forwards.remove(id).is_some()}));
        }
        if !matches!(name, "ssh_exec" | "ssh_search" | "sftp_list" | "sftp_read"
            | "sftp_write" | "sftp_replace" | "sftp_mkdir" | "forward_open") {
            return Err(format!("Unknown tool {name}"));
        }
        let alias = required(args, "host")?;
        let hosts = hosts()?;
        let host = hosts.get(alias).ok_or("Host alias is missing from the local Remote SSH host list")?;
        if let Some(config) = &host.codespace_config {
            if !config.is_file() {
                return Err(format!("Generate the GitHub CLI SSH configuration at {}", config.display()));
            }
            transport::check_codespace(host)?;
        }
        match name {
            "ssh_exec" => {
                let command = required(args, "command")?;
                if command.is_empty() || command.len() > 8192 || command.contains('\0') {
                    return Err("Provide a nonempty command of at most 8192 bytes".into());
                }
                let command = if args.get("path").is_some() {
                    format!("cd {} && {command}", shell_quote(path(args)?))
                } else {
                    command.into()
                };
                let seconds = args["timeout_seconds"].as_u64().unwrap_or(25).clamp(1, 45);
                Ok(run(transport::ssh(host, Some(&command)), None, seconds)?.result())
            }
            "ssh_search" => {
                let query = required(args, "query")?;
                if query.len() > 4096 || query.is_empty() || query.contains(['\0', '\n', '\r']) {
                    return Err("Provide a nonempty single-line query of at most 4096 bytes".into());
                }
                let path = shell_quote(path(args)?);
                let query = shell_quote(query);
                let mode = if args["regex"].as_bool().unwrap_or(false) { "" } else { "-F" };
                let command = format!("rg --color never --no-heading -n -H -m 100 {mode} -- {query} {path}");
                let output = run(transport::ssh(host, Some(&command)), None, 25)?;
                let mut result = output.result();
                result["matched"] = json!(match output.code {
                    Some(0) => Some(true), Some(1) => Some(false), _ => None,
                });
                Ok(result)
            }
            "forward_open" => {
                self.forwards.retain(|_, forward| forward.running());
                if self.forwards.len() >= 16 { return Err("Close an existing tunnel first".into()); }
                let local = port(args, "local_port")?;
                let remote = port(args, "remote_port")?;
                self.next_id += 1;
                let id = format!("forward-{}", self.next_id);
                let forward = Forward::open(&id, alias, host, local, remote)?;
                let info = forward.info.clone();
                self.forwards.insert(id, forward);
                Ok(info)
            }
            _ => {
                let path = path(args)?;
                let scratch = ScratchDir::new()?;
                match name {
                    "sftp_list" => {
                        let listing = transport::sftp(host, &format!("ls -l \"{path}\"\n"), scratch.path())?;
                        Ok(json!({"listing":listing}))
                    }
                    "sftp_mkdir" => {
                        transport::sftp(host, &format!("mkdir \"{path}\"\n"), scratch.path())?;
                        Ok(json!({"created":path}))
                    }
                    "sftp_read" => {
                        let text = read_text(host, path, &scratch)?;
                        Ok(json!({"path":path,"sha256":hash(&text),"text":text}))
                    }
                    "sftp_write" if args["create"].as_bool() == Some(true) => {
                        write_text(host, path, required(args, "text")?, &scratch, true)
                    }
                    "sftp_write" | "sftp_replace" => {
                        let previous = read_text(host, path, &scratch)?;
                        if hash(&previous) != required(args, "sha256")? {
                            return Err("Remote file changed. Read it again before editing.".into());
                        }
                        let text = if name == "sftp_replace" {
                            let old = required(args, "old_text")?;
                            if old.is_empty() || previous.match_indices(old).count() != 1 {
                                return Err("old_text must occur exactly once".into());
                            }
                            previous.replacen(old, required(args, "new_text")?, 1)
                        } else {
                            required(args, "text")?.into()
                        };
                        write_text(host, path, &text, &scratch, false)
                    }
                    _ => unreachable!(),
                }
            }
        }
    }
}

fn tools() -> Vec<Value> {
    let mut list = Vec::new();
    let string = json!({"type":"string"});
    let integer = json!({"type":"integer","minimum":1,"maximum":65535});
    let boolean = json!({"type":"boolean"});
    let mut add = |name: &str, description: &str, fields: &[(&str, &Value)], required: &[&str], read_only: bool| {
        let properties: serde_json::Map<String, Value> = fields.iter()
            .map(|(k, v)| (k.to_string(), (*v).clone())).collect();
        list.push(json!({
            "name":name,"description":description,
            "inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false},
            "annotations":{"readOnlyHint":read_only,"openWorldHint":true}
        }));
    };
    let host = ("host", &string);
    let path = ("path", &string);
    let text = ("text", &string);
    let sha = ("sha256", &string);
    add("ssh_hosts", "List configured SSH and GitHub Codespaces aliases.", &[], &[], true);
    add("ssh_exec", "Run a noninteractive shell command on a configured host. Optional path sets the working directory. Timeout defaults to 25 seconds and is capped at 45.", &[host,path,("command",&string),("timeout_seconds",&integer)], &["host","command"], false);
    add("ssh_search", "Search remote files with ripgrep. Searches literal text unless regex is true.", &[host,path,("query",&string),("regex",&boolean)], &["host","path","query"], true);
    add("sftp_list", "List a remote directory over SFTP.", &[host,path], &["host","path"], true);
    add("sftp_read", "Read a remote UTF-8 file over SFTP and return its SHA-256 and text.", &[host,path], &["host","path"], true);
    add("sftp_write", "Write a remote UTF-8 file over SFTP. Supply sha256 from sftp_read to overwrite, or set create=true to create only.", &[host,path,text,sha,("create",&boolean)], &["host","path","text"], false);
    add("sftp_replace", "Replace one exact occurrence in a UTF-8 file over SFTP. Supply sha256 from sftp_read.", &[host,path,sha,("old_text",&string),("new_text",&string)], &["host","path","sha256","old_text","new_text"], false);
    add("sftp_mkdir", "Create a directory over SFTP. The parent must exist.", &[host,path], &["host","path"], false);
    add("forward_open", "Forward a local loopback TCP port to a port on the SSH server's loopback interface.", &[host,("local_port",&integer),("remote_port",&integer)], &["host","local_port","remote_port"], false);
    add("forward_list", "List active tunnels owned by this plugin session.", &[], &[], true);
    add("forward_close", "Close an open tunnel by its ID.", &[("id",&string)], &["id"], false);
    list
}

fn rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn rpc(server: &mut Server, request: Value) -> Option<Value> {
    let id = request.get("id")?.clone();
    if request["jsonrpc"] != "2.0" {
        return Some(rpc_error(id, -32600, "Invalid Request"));
    }
    let result = match request["method"].as_str() {
        Some("initialize") => {
            let version = match request["params"]["protocolVersion"].as_str() {
                Some(version @ ("2025-11-25" | "2025-06-18" | "2025-03-26" | "2024-11-05")) => version,
                _ => "2025-11-25",
            };
            json!({"protocolVersion":version,"capabilities":{"tools":{}},"serverInfo":{"name":"remote-ssh","version":env!("CARGO_PKG_VERSION")}})
        }
        Some("ping") => json!({}),
        Some("tools/list") => json!({"tools":tools()}),
        Some("tools/call") => {
            let params = &request["params"];
            let Some(name) = params["name"].as_str() else {
                return Some(rpc_error(id, -32602, "Missing tool name"));
            };
            match server.call(name, &params["arguments"]) {
                Ok(value) => json!({"content":[{"type":"text","text":value.to_string()}]}),
                Err(error) => json!({"isError":true,"content":[{"type":"text","text":error}]}),
            }
        }
        _ => return Some(rpc_error(id, -32601, "Method not found")),
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
}

fn main() -> io::Result<()> {
    let mut server = Server::default();
    let mut stdout = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let line = line?;
        let reply = match serde_json::from_str(&line) {
            Ok(request) => rpc(&mut server, request),
            Err(_) => Some(rpc_error(Value::Null, -32700, "Parse error")),
        };
        if let Some(reply) = reply {
            serde_json::to_writer(&mut stdout, &reply)?;
            stdout.write_all(b"\n")?;
            stdout.flush()?;
        }
    }
    Ok(())
}
