//! Best-effort `~/.ssh/config` parser → importable host profiles.
//!
//! Supports the common subset: `Host` blocks with `HostName`, `User`, `Port`,
//! `IdentityFile`, and `ProxyJump`. Wildcard host patterns (`*`, `?`) are skipped
//! (they are defaults, not concrete hosts). `Include` directives are not followed.

use serde::Serialize;
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportedJump {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub identity_file: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportedHost {
    pub alias: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub identity_file: Option<String>,
    pub jump: Option<ImportedJump>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_command: Option<String>,
}

/// Shell wrapper programs forbidden in `ProxyCommand` — Catio spawns the command
/// directly without invoking `sh -c` / `cmd /c` / `powershell`.
const FORBIDDEN_PROXY_SHELLS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "ash",
    "ksh",
    "csh",
    "tcsh",
    "fish",
    "cmd",
    "powershell",
    "pwsh",
    "wsl",
    "command",
];

/// Validate a `%h` host token substituted into `ProxyCommand`: must be non-empty,
/// must not start with `-` (prevents option injection), and must contain only safe
/// hostname / IP literal characters (zero whitespace or shell metacharacters).
pub fn validate_proxy_command_host(host: &str) -> Result<(), String> {
    let trimmed = host.trim();
    if trimmed.is_empty() || trimmed != host {
        return Err("ProxyCommand host (%h) must not be empty or contain whitespace".into());
    }
    if host.starts_with('-') {
        return Err("ProxyCommand host (%h) must not start with '-'".into());
    }
    if !host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '_'))
    {
        return Err("ProxyCommand host (%h) contains disallowed shell metacharacters".into());
    }
    Ok(())
}

fn program_basename_lower(program: &str) -> String {
    let name = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    name.strip_suffix(".exe").unwrap_or(&name).to_string()
}

/// Tokenize a `ProxyCommand` template without invoking a shell, rejecting shell
/// metacharacters (`;`, `|`, `&`, `$`, `` ` ``, `(`, `)`, `<`, `>`, newlines, NUL)
/// and shell wrappers (`sh`, `bash`, `cmd`, `powershell`, etc.).
fn tokenize_proxy_command(template: &str) -> Result<Vec<String>, String> {
    let trimmed = template.trim();
    if trimmed.is_empty() {
        return Err("ProxyCommand must not be empty".into());
    }
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = trimmed.chars().peekable();

    while let Some(ch) = chars.next() {
        if matches!(ch, '\0' | '\r' | '\n') {
            return Err("ProxyCommand must not contain control characters".into());
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur.push(ch);
            }
            continue;
        }
        if in_double {
            match ch {
                '"' => in_double = false,
                '$' | '`' => {
                    return Err("ProxyCommand must not contain shell expansion characters".into());
                }
                '\\' => {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    } else {
                        return Err("ProxyCommand has trailing escape inside double quotes".into());
                    }
                }
                _ => cur.push(ch),
            }
            continue;
        }
        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            ';' | '|' | '&' | '$' | '`' | '(' | ')' | '<' | '>' | '!' => {
                return Err(format!(
                    "ProxyCommand contains disallowed shell metacharacter '{ch}'"
                ));
            }
            c if c.is_whitespace() => {
                if !cur.is_empty() {
                    args.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(ch),
        }
    }

    if in_single || in_double {
        return Err("ProxyCommand has unclosed quote".into());
    }
    if !cur.is_empty() {
        args.push(cur);
    }
    if args.is_empty() {
        return Err("ProxyCommand must not be empty".into());
    }

    let base = program_basename_lower(&args[0]);
    if FORBIDDEN_PROXY_SHELLS.contains(&base.as_str()) {
        return Err(format!(
            "ProxyCommand shell wrapper '{base}' is forbidden; invoke the proxy binary directly"
        ));
    }
    if base == "env" {
        // Disallow `env sh -c ...` shell smuggling.
        if let Some(next_prog) = args.iter().skip(1).find(|a| !a.starts_with('-') && !a.contains('=')) {
            let next_base = program_basename_lower(next_prog);
            if FORBIDDEN_PROXY_SHELLS.contains(&next_base.as_str()) {
                return Err(format!(
                    "ProxyCommand shell wrapper 'env {next_base}' is forbidden"
                ));
            }
        }
    }

    Ok(args)
}

/// Validate a raw `ProxyCommand` template during `~/.ssh/config` import (no host/port yet).
pub fn validate_proxy_command_template(template: &str) -> Result<(), String> {
    tokenize_proxy_command(template).map(|_| ())
}

/// Parse, validate, and expand `%h` / `%p` / `%%` in a `ProxyCommand` template into
/// `(program, args)` suitable for direct `Command::new(program).args(args)` execution
/// WITHOUT a shell (`sh -c` is strictly forbidden).
pub fn parse_and_validate_proxy_command(
    template: &str,
    host: &str,
    port: u16,
) -> Result<(String, Vec<String>), String> {
    validate_proxy_command_host(host)?;
    if port == 0 {
        return Err("ProxyCommand port (%p) must be between 1 and 65535".into());
    }
    let raw_tokens = tokenize_proxy_command(template)?;
    let port_str = port.to_string();

    let mut expanded = Vec::with_capacity(raw_tokens.len());
    for token in raw_tokens {
        let mut out = String::with_capacity(token.len());
        let mut chars = token.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '%' {
                match chars.next() {
                    Some('h') => out.push_str(host),
                    Some('p') => out.push_str(&port_str),
                    Some('%') => out.push('%'),
                    Some(other) => {
                        return Err(format!("Unsupported ProxyCommand token '%{other}'"));
                    }
                    None => out.push('%'),
                }
            } else {
                out.push(c);
            }
        }
        expanded.push(out);
    }

    let program = expanded.remove(0);
    // Re-check expanded program name in case someone wrote `%h` as program.
    let base = program_basename_lower(&program);
    if FORBIDDEN_PROXY_SHELLS.contains(&base.as_str()) {
        return Err(format!(
            "ProxyCommand shell wrapper '{base}' is forbidden"
        ));
    }
    Ok((program, expanded))
}

fn ssh_config_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(PathBuf::from(home).join(".ssh").join("config"))
}

#[derive(Default, Clone)]
struct RawBlock {
    aliases: Vec<String>,
    hostname: Option<String>,
    user: Option<String>,
    port: Option<u16>,
    identity_file: Option<String>,
    proxy_jump: Option<String>,
    proxy_command: Option<String>,
}

/// Split an ssh_config line into (keyword, value). Supports both `Key value`
/// and `Key=value` forms; trims surrounding quotes on the value.
fn split_kv(line: &str) -> (&str, &str) {
    let sep = line
        .char_indices()
        .find(|&(_, c)| c == '=' || c.is_whitespace())
        .map(|(i, _)| i);
    match sep {
        Some(i) => {
            let key = line[..i].trim();
            let rest = line[i..].trim_start_matches(|c: char| c == '=' || c.is_whitespace());
            (key, rest.trim().trim_matches('"'))
        }
        None => (line, ""),
    }
}

/// Parse `[user@]host[:port]` into a jump hop (used for literal ProxyJump specs).
fn parse_jump_literal(spec: &str) -> ImportedJump {
    let (user, hostport) = match spec.split_once('@') {
        Some((u, h)) => (u.to_string(), h),
        None => (String::new(), spec),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse().unwrap_or(22)),
        None => (hostport.to_string(), 22),
    };
    ImportedJump { host, port, user, identity_file: None }
}

pub fn parse_ssh_config(content: &str) -> Vec<ImportedHost> {
    let mut blocks: Vec<RawBlock> = Vec::new();
    let mut cur: Option<RawBlock> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = split_kv(line);
        let key_lc = key.to_ascii_lowercase();
        if key_lc == "host" {
            if let Some(b) = cur.take() {
                blocks.push(b);
            }
            let aliases = value.split_whitespace().map(|s| s.to_string()).collect();
            cur = Some(RawBlock { aliases, ..Default::default() });
        } else if let Some(b) = cur.as_mut() {
            match key_lc.as_str() {
                "hostname" => b.hostname = Some(value.to_string()),
                "user" => b.user = Some(value.to_string()),
                "port" => b.port = value.parse().ok(),
                // Honor only the first IdentityFile.
                "identityfile" if b.identity_file.is_none() => {
                    b.identity_file = Some(value.to_string())
                }
                "proxyjump" => {
                    let first = value.split(',').next().unwrap_or("").trim();
                    if !first.is_empty() && !first.eq_ignore_ascii_case("none") {
                        b.proxy_jump = Some(first.to_string());
                    }
                }
                "proxycommand" => {
                    let cmd = value.trim();
                    if !cmd.is_empty()
                        && !cmd.eq_ignore_ascii_case("none")
                        && validate_proxy_command_template(cmd).is_ok()
                    {
                        b.proxy_command = Some(cmd.to_string());
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(b) = cur.take() {
        blocks.push(b);
    }

    // Index every concrete alias so a ProxyJump that names another Host block
    // resolves to that block's real HostName/User/Port.
    let mut by_alias: HashMap<String, RawBlock> = HashMap::new();
    for b in &blocks {
        for a in &b.aliases {
            by_alias.entry(a.clone()).or_insert_with(|| b.clone());
        }
    }

    let mut out: Vec<ImportedHost> = Vec::new();
    for b in &blocks {
        for alias in &b.aliases {
            if alias.contains('*') || alias.contains('?') {
                continue;
            }
            let jump = b.proxy_jump.as_ref().map(|pj| match by_alias.get(pj) {
                Some(jb) => ImportedJump {
                    host: jb.hostname.clone().unwrap_or_else(|| pj.clone()),
                    port: jb.port.unwrap_or(22),
                    user: jb.user.clone().unwrap_or_default(),
                    identity_file: jb.identity_file.clone(),
                },
                None => parse_jump_literal(pj),
            });
            out.push(ImportedHost {
                alias: alias.clone(),
                host: b.hostname.clone().unwrap_or_else(|| alias.clone()),
                port: b.port.unwrap_or(22),
                user: b.user.clone().unwrap_or_default(),
                identity_file: b.identity_file.clone(),
                jump,
                proxy_command: b.proxy_command.clone(),
            });
        }
    }
    out
}

/// Read and parse `~/.ssh/config`. Missing file → empty list (not an error).
#[tauri::command]
pub fn import_ssh_config() -> Result<Vec<ImportedHost>, String> {
    let path = match ssh_config_path() {
        Some(p) => p,
        None => return Ok(Vec::new()),
    };
    match std::fs::read_to_string(&path) {
        Ok(content) => Ok(parse_ssh_config(&content)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("读取 {} 失败: {}", path.display(), e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_basic_blocks_and_skips_wildcards() {
        let cfg = "\
Host *
    User default

Host prod-web
    HostName 10.0.0.5
    User deploy
    Port 2222
    IdentityFile ~/.ssh/id_ed25519

Host bastion
    HostName bastion.example.com
    User ec2-user

Host behind
    HostName 10.0.0.9
    ProxyJump bastion
";
        let hosts = parse_ssh_config(cfg);
        // wildcard "*" skipped → 3 concrete hosts
        assert_eq!(hosts.len(), 3);

        let prod = hosts.iter().find(|h| h.alias == "prod-web").unwrap();
        assert_eq!(prod.host, "10.0.0.5");
        assert_eq!(prod.user, "deploy");
        assert_eq!(prod.port, 2222);
        assert_eq!(prod.identity_file.as_deref(), Some("~/.ssh/id_ed25519"));
        assert!(prod.jump.is_none());

        let behind = hosts.iter().find(|h| h.alias == "behind").unwrap();
        let jump = behind.jump.as_ref().unwrap();
        assert_eq!(jump.host, "bastion.example.com");
        assert_eq!(jump.user, "ec2-user");
        assert_eq!(jump.port, 22);
    }

    #[test]
    fn handles_equals_form_and_literal_proxyjump() {
        let cfg = "Host=db\nHostName=db.internal\nProxyJump=jumper@gw.example.com:2200\n";
        let hosts = parse_ssh_config(cfg);
        assert_eq!(hosts.len(), 1);
        let jump = hosts[0].jump.as_ref().unwrap();
        assert_eq!(jump.host, "gw.example.com");
        assert_eq!(jump.user, "jumper");
        assert_eq!(jump.port, 2200);
    }

    #[test]
    fn parses_valid_proxy_command_and_rejects_shell_injection() {
        let cfg = "\
Host cf-db
    HostName db.internal.example
    User ops
    ProxyCommand cloudflared access ssh --hostname %h --port %p

Host unsafe-shell
    HostName 10.0.0.2
    ProxyCommand sh -c 'nc %h %p'
";
        let hosts = parse_ssh_config(cfg);
        let cf = hosts.iter().find(|h| h.alias == "cf-db").unwrap();
        assert_eq!(
            cf.proxy_command.as_deref(),
            Some("cloudflared access ssh --hostname %h --port %p")
        );
        let unsafe_host = hosts.iter().find(|h| h.alias == "unsafe-shell").unwrap();
        assert!(
            unsafe_host.proxy_command.is_none(),
            "sh -c ProxyCommand must be dropped during ssh_config import"
        );

        // Expansion succeeds for valid host/port
        let (prog, args) = parse_and_validate_proxy_command(
            "cloudflared access ssh --hostname %h --port %p",
            "db.internal.example",
            2222,
        )
        .unwrap();
        assert_eq!(prog, "cloudflared");
        assert_eq!(
            args,
            vec!["access", "ssh", "--hostname", "db.internal.example", "--port", "2222"]
        );

        // Reject shell metacharacters in %h
        for bad_host in [
            "db;rm -rf /",
            "db|cat /etc/passwd",
            "$(whoami).evil",
            "`id`",
            "host with space",
            "-oProxyCommand=evil",
            "",
        ] {
            assert!(
                parse_and_validate_proxy_command("nc %h %p", bad_host, 22).is_err(),
                "must reject dangerous host: {bad_host}"
            );
        }

        // Reject port 0 and shell wrappers
        assert!(parse_and_validate_proxy_command("nc %h %p", "10.0.0.1", 0).is_err());
        for bad_cmd in [
            "sh -c 'nc %h %p'",
            "/bin/bash -c 'nc %h %p'",
            "cmd.exe /c nc %h %p",
            "powershell -Command nc %h %p",
            "env sh -c 'nc %h %p'",
            "nc %h %p; id",
            "nc %h %p | tee /tmp/x",
            "nc $(echo %h) %p",
        ] {
            assert!(
                parse_and_validate_proxy_command(bad_cmd, "10.0.0.1", 22).is_err(),
                "must reject dangerous ProxyCommand: {bad_cmd}"
            );
        }
    }
}
