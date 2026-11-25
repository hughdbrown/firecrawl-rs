//! Text that connects AI agents to this server.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::json;

/// Stands in for an API key, which the app doesn't know: only hashes are stored.
const KEY_PLACEHOLDER: &str = "YOUR_API_KEY";
const NAME: &str = "ferrocrawl";

/// What an agent needs to reach the server.
#[derive(Debug, Clone, Copy)]
pub struct Target<'a> {
    pub binary: &'a Path,
    pub url: &'a str,
    pub auth: bool,
}

impl Target<'_> {
    fn args(&self) -> Vec<String> {
        ["mcp", "--api-url", self.url].map(String::from).to_vec()
    }

    /// The arguments of `claude` that add the server to Claude Code, for every project of this
    /// user.
    #[must_use]
    pub fn claude_args(&self) -> Vec<String> {
        let mut args = ["mcp", "add", "--scope", "user", NAME]
            .map(String::from)
            .to_vec();
        if self.auth {
            args.extend(["-e".into(), format!("FERROCRAWL_API_KEY={KEY_PLACEHOLDER}")]);
        }
        args.extend(["--".into(), self.binary.display().to_string()]);
        args.extend(self.args());
        args
    }

    /// The same as a command to paste into a terminal.
    #[must_use]
    pub fn claude_command(&self) -> String {
        std::iter::once("claude".to_string())
            .chain(self.claude_args())
            .map(|word| quote(&word))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The `mcpServers` entry other agents take.
    #[must_use]
    pub fn mcp_json(&self) -> String {
        let mut server = json!({
            "command": self.binary.display().to_string(),
            "args": self.args(),
        });
        if self.auth {
            server["env"] = json!({ "FERROCRAWL_API_KEY": KEY_PLACEHOLDER });
        }
        format!("{:#}", json!({ "mcpServers": { NAME: server } }))
    }

    /// How to use the API key.
    #[must_use]
    pub fn key_help(&self) -> String {
        if !self.auth {
            return format!(
                "ferrocrawl at {} needs no API key: any program on this machine may use it.\n\
                 Firecrawl SDKs insist on one, so give them any text, such as fc-local.\n\
                 To require keys, open Settings in the menu and generate one.\n",
                self.url
            );
        }
        format!(
            "ferrocrawl at {} requires an API key. Generate one in Settings; it is shown once.\n\
             HTTP:           Authorization: Bearer {KEY_PLACEHOLDER}\n\
             Firecrawl SDKs: FIRECRAWL_API_URL={} FIRECRAWL_API_KEY={KEY_PLACEHOLDER}\n",
            self.url, self.url
        )
    }
}

/// Claude Code's program, in the places the service's tools are looked for.
#[must_use]
pub fn find_claude(home: &Path) -> Option<PathBuf> {
    let path = fc_service::tool_path(std::env::var_os("PATH"), home);
    std::env::split_paths(&path)
        .chain([home.join(".claude/local")])
        .map(|dir| dir.join("claude"))
        .find(|file| file.is_file())
}

/// Add the server to Claude Code by running `claude` with [`Target::claude_args`]. An entry
/// from an earlier run is replaced. Takes a few seconds: call off the main thread.
///
/// # Errors
/// What `claude` said, if it refused or couldn't be run.
pub fn add_to_claude(claude: &Path, args: &[String], home: &Path) -> Result<String, String> {
    let run = |args: &[String]| {
        let mut command = Command::new(claude);
        command
            .args(args)
            // `claude` is a script: its interpreter is found like the service's tools.
            .env(
                "PATH",
                fc_service::tool_path(std::env::var_os("PATH"), home),
            )
            .current_dir(home);
        fc_service::run_bounded(command, Duration::from_secs(60))
            .map_err(|e| format!("{} could not be run: {e}", claude.display()))
    };
    // `add` refuses a name that exists, as it does after the API address changed. There may be
    // nothing to remove.
    run(&["mcp", "remove", "--scope", "user", NAME].map(String::from))?;
    let output = run(args)?;
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if output.status.success() {
        Ok(said.trim().to_string())
    } else {
        Err(said.trim().to_string())
    }
}

/// Quote a word for a POSIX shell.
fn quote(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-:=@%+,".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        word.into()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(binary: &str, auth: bool) -> Target<'_> {
        Target {
            binary: Path::new(binary),
            url: "http://127.0.0.1:3002",
            auth,
        }
    }

    #[test]
    fn commands_survive_the_shell() {
        assert_eq!(
            target("/Users/a/.local/bin/ferrocrawl", false).claude_command(),
            "claude mcp add --scope user ferrocrawl -- /Users/a/.local/bin/ferrocrawl mcp --api-url http://127.0.0.1:3002"
        );
        let odd = "/Users/o'b $(id)/ferrocrawl";
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("printf '%s\\n' {}", quote(odd)))
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("{odd}\n")
        );
    }

    /// A stand-in for `claude` that appends its arguments to `calls` and fails as told.
    fn fake_claude(dir: &Path, add_status: u8) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let file = dir.join("claude");
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> \"{}/calls\"\n[ \"$2\" = remove ] && exit 1\n\
             echo said-out; echo said-err >&2; exit {add_status}\n",
            dir.display()
        );
        std::fs::write(&file, script).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        file
    }

    #[test]
    fn adding_to_claude_code_replaces_an_earlier_entry_and_reports_what_claude_said() {
        let dir = tempfile::tempdir().unwrap();
        let args = target("/b/ferro crawl", false).claude_args();
        let claude = fake_claude(dir.path(), 0);
        assert_eq!(
            add_to_claude(&claude, &args, dir.path()),
            Ok("said-out\nsaid-err".into())
        );
        // Removing found nothing (it failed), which must not stop the add. Arguments arrive
        // whole: no shell is involved.
        assert_eq!(
            std::fs::read_to_string(dir.path().join("calls")).unwrap(),
            "mcp remove --scope user ferrocrawl\n\
             mcp add --scope user ferrocrawl -- /b/ferro crawl mcp --api-url http://127.0.0.1:3002\n"
        );
        let refusing = fake_claude(dir.path(), 1);
        assert_eq!(
            add_to_claude(&refusing, &args, dir.path()),
            Err("said-out\nsaid-err".into())
        );
        let missing = add_to_claude(Path::new("/nonexistent/claude"), &args, dir.path());
        assert!(missing.unwrap_err().contains("could not be run"));
    }

    #[test]
    fn claude_is_found_where_it_is_usually_installed() {
        let home = tempfile::tempdir().unwrap();
        let found = find_claude(home.path());
        assert!(found.is_none_or(|p| !p.starts_with(home.path())));
        let local = home.path().join(".local/bin");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(local.join("claude"), "").unwrap();
        // Unless one earlier on this machine's PATH wins.
        let found = find_claude(home.path()).unwrap();
        assert!(found.ends_with("claude") && found.is_file());
    }

    #[test]
    fn a_key_is_mentioned_only_when_one_is_needed() {
        for auth in [false, true] {
            let t = target("/x", auth);
            for text in [t.claude_command(), t.mcp_json(), t.key_help()] {
                assert_eq!(text.contains(KEY_PLACEHOLDER), auth, "{text}");
            }
            let json: serde_json::Value = serde_json::from_str(&t.mcp_json()).unwrap();
            assert_eq!(json["mcpServers"]["ferrocrawl"]["args"][0], "mcp");
            assert_eq!(json["mcpServers"]["ferrocrawl"]["command"], "/x");
        }
    }
}
