//! What an agent is told about sandboxes outside the MCP server: the block
//! a person pastes into `CLAUDE.md` or `AGENTS.md`, which `enclo setup
//! --print` prints and the README holds byte for byte, and the line that
//! lets Codex call the tools without asking each time.
//!
//! It says the same things as the server's own instructions, `mcp.rs`
//! `instructions()`, in the words a project file uses.

/// The block for `CLAUDE.md` or `AGENTS.md`.
pub const AGENT_GUIDE: &str = "\
## Sandboxes

Use the enclo tools to run code you have not read, to install packages,
and for builds and tests that should not touch this computer.

- A sandbox is a Wolfi Linux microVM. Commands run with bash as `user` in
  /home/user, with passwordless sudo. Node.js, Python, Go, Rust, Java, Ruby,
  PHP, .NET, Docker, git and gh are installed, and `sudo apk add` installs
  more. It uses glibc and this computer's CPU, arm64 on Apple silicon, so
  most prebuilt Linux binaries for that CPU run as they are.
- Node.js is 24. `nvm install 22`, or `nvm install` by an .nvmrc, switches
  every later command to another version, and `nvm use` between them.
- It has internet access and no access to this computer: no directory of it
  is shared. Copy a project in with `push`, which leaves out what .gitignore
  does, and read files back with `read_file`, with `encoding: \"base64\"` for
  binary ones.
- The sandbox stays up between calls. The first `run` boots it and later
  ones start at once. Files and packages always persist.
- For a big build, `create` one with more `cpus` and `memory_mib` before
  the first `run`. `create` with a `name`, set it up and `shutdown` to keep
  it: a later session starts from a copy with `create` and `from`.
- Background processes persist while the sandbox is up, and it shuts down
  after 15 minutes with no command running, even if a server in it is still
  serving. Start a server with `nohup CMD > /tmp/server.log 2>&1 &` and use
  it from later calls. What a background process prints after its command
  returned is lost unless it is redirected.
- Several commands can run at once.
- A command that takes over 45 seconds comes back with an `exec_id`. Call
  `run` again with it to wait for more.
- `stop` ends a command and leaves the sandbox up. `shutdown` powers the
  sandbox off, and the next `run` boots it again with its files.
- Docker and Compose run inside the sandbox, a few seconds after it boots.
- The first sandbox downloads enclo's image, which takes a few minutes once.
  A call that says so works when you try it again a little later.
";

/// The setting that lets Codex call enclo's tools without asking, for the
/// `[mcp_servers.enclo]` table of `~/.codex/config.toml`.
pub const CODEX_APPROVAL: &str = "default_tools_approval_mode = \"approve\"";

#[cfg(test)]
mod tests {
    use super::*;

    /// Every fact an agent needs, by words each text must hold.
    pub(crate) const REQUIRED: [&str; 10] = [
        "Background processes",
        "15 minutes",
        "Several commands can run at once",
        "stop",
        "shutdown",
        "push",
        "base64",
        "Docker",
        "apk add",
        "exec_id",
    ];

    #[test]
    fn the_readme_holds_the_guide_and_the_codex_line() {
        let readme = include_str!("../../../README.md");
        assert!(
            readme.contains(AGENT_GUIDE),
            "README.md does not hold AGENT_GUIDE"
        );
        assert!(readme.contains(CODEX_APPROVAL));
    }

    #[test]
    fn the_guide_and_the_instructions_say_everything_and_nothing_stale() {
        let instructions = crate::mcp::instructions();
        for (name, text) in [
            ("AGENT_GUIDE", AGENT_GUIDE),
            ("INSTRUCTIONS", instructions.as_str()),
        ] {
            for words in REQUIRED {
                assert!(
                    text.to_lowercase().contains(&words.to_lowercase()),
                    "{name} does not say {words:?}"
                );
            }
            for stale in [
                "one command at a time",
                "boots the VM, runs one shell command",
            ] {
                assert!(!text.contains(stale), "{name} still says {stale:?}");
            }
        }
        assert!(AGENT_GUIDE.lines().count() <= 40);
        assert!(AGENT_GUIDE.lines().all(|line| line.chars().count() <= 80));
    }
}
