# Remote SSH for Codex

Remote SSH provides 11 tools for configured hosts. Run noninteractive commands, search remote files with ripgrep, browse directories, create and edit UTF-8 files over SFTP, and open or close local previews over SSH.

## Install on Windows

For the prebuilt Windows package, download the ZIP from [GitHub Releases](https://github.com/Mehul945/codex-remote-ssh/releases/latest) and extract it.

Open PowerShell in this marketplace root. If the plugin's `bin/remote-ssh.exe` is missing, run `.\build.ps1` first. Building from source requires Rust and Cargo. Then register the marketplace:

```powershell
codex plugin marketplace add .
```

The installed plugin runs a single Rust executable and uses the OpenSSH `ssh.exe` and `sftp.exe` already on your PATH. Keep the marketplace folder somewhere stable. Restart the desktop app, open Plugins, select **Local Remote SSH**, and install **Remote SSH**. Start a local Codex chat and select the plugin. See [OpenAI's local marketplace instructions](https://developers.openai.com/plugins/build/plugins#add-a-marketplace-from-the-cli).

The manifest currently points to a Windows executable. For other operating systems, build the same Cargo package, copy its binary into the plugin's `bin/` folder, and change the command in `mcp.json` to omit `.exe`.

## Connect a host

1. Set up an alias in your OpenSSH config. For example:

   ```sshconfig
   Host devbox
       HostName dev.example.com
       User deploy
       IdentityFile ~/.ssh/id_ed25519
   ```

2. Connect using `ssh devbox` in your terminal. Verify the host key and make sure your key or SSH agent supports noninteractive login. The plugin requires an already trusted host key.
3. Create `%USERPROFILE%\.ssh\codex-remote-ssh.json` as UTF-8 with the aliases you want the plugin to use. You can override the location with the `REMOTE_SSH_HOSTS_FILE` environment variable.

   ```json
   ["devbox"]
   ```

4. Ask Codex to run `pwd` on `devbox`, find references to a symbol under `/srv/app`, or open remote port 3000 on local port 13000. That forward is reachable at `http://127.0.0.1:13000` for an HTTP service.

## Connect a GitHub Codespace

Install GitHub CLI (`gh`) and sign in with access to Codespaces. If your current CLI login needs the scope, run `gh auth refresh -h github.com -s codespace`. Get the Codespace name from `gh codespace list`. Start or wake the Codespace with `gh codespace ssh --codespace YOUR_CODESPACE`, then exit the interactive SSH session.

Generate a dedicated OpenSSH config in PowerShell. Omit `--codespace YOUR_CODESPACE` to generate entries for all your available Codespaces.

```powershell
$codespaces = gh codespace ssh --config --codespace YOUR_CODESPACE
if ($LASTEXITCODE -eq 0) {
    $codespaces | Set-Content -Encoding utf8NoBOM -LiteralPath "$env:USERPROFILE\.ssh\codex-codespaces.ssh"
}
```

Use PowerShell 7 for that command. Copy the exact name after `Host` in the generated file into the right side of the `codespaces` map in `codex-remote-ssh.json`. Pick any short alias for the left side. The old JSON array still works for ordinary SSH hosts.

```json
{
  "ssh": ["devbox"],
  "codespaces": { "repo-dev": "cs.YOUR_CODESPACE.main" }
}
```

Ask Codex to run `pwd` on `repo-dev`, search under `/workspaces`, or forward a development port. The same SFTP tools work if the Codespace's SSH server provides the SFTP subsystem. If the generated `ProxyCommand` includes a Windows executable path with spaces, quote that path or replace it with `gh` if `gh` is on PATH. `REMOTE_SSH_CODESPACES_CONFIG` can point to a different absolute config path.

The plugin uses GitHub CLI's authenticated SSH proxy and remembers the first SSH host key in `~/.ssh/codex-codespaces-known_hosts`. If a rebuild changes the key, verify the rebuilt Codespace before removing the old entry. See [GitHub CLI's Codespaces SSH guide](https://cli.github.com/manual/gh_codespace_ssh).

## Behavior

- Command execution uses the host's shell. Working directory and search tools expect POSIX paths and shell syntax. Search requires `rg` on the remote host. Commands return output, exit status, and whether they hit a timeout. A local timeout closes the SSH connection. A detached remote process may keep running.
- SFTP edits support UTF-8 files up to 128 KiB. Existing files require the SHA-256 returned by a read. The server checks the hash before writing, then publishes the edit by rename. This check does not lock the file against other writers. A replacement preserves normal permission bits. Rename can change inode, ownership, or ACLs, so use a different editing method for files that rely on special metadata. Create-only writes need the OpenSSH SFTP hardlink extension.
- Forwarded ports bind to loopback on both sides. A tunnel lives in the plugin session that opened it. Use `forward_list` and `forward_close` in that session, or end the session to stop its tunnels. The SSH server must permit forwarding.
