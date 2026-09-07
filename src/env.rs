//! books' own configuration — the one file this tool writes without being asked.
//!
//! It lives at the knowledge base root and names the interpreter that runs
//! knowledge-rag. Keeping it out of the binary means relocating the venv is a
//! one-line edit rather than a rebuild — which matters, because a venv hardcodes
//! its own absolute path in `pyvenv.cfg` and in every shebang under `bin/`, so
//! moving one means recreating it and repointing this file.

use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

/// How to launch the daemon.
#[derive(Debug, Clone)]
pub struct Env {
    pub python: PathBuf,
    pub module: String,
}

impl Default for Env {
    fn default() -> Self {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        Self {
            python: home.join("books/engine/bin/python"),
            module: "mcp_server.server".into(),
        }
    }
}

pub fn path(root: &Path) -> PathBuf {
    root.join("books-env")
}

/// Read `<root>/books-env`, writing a default one if it is absent.
///
/// Returns whether the file had to be created, so the screen can say so rather
/// than silently leaving a new file behind.
pub fn load_or_create(root: &Path) -> Result<(Env, bool)> {
    let file = path(root);
    if let Ok(raw) = fs::read_to_string(&file) {
        return Ok((parse(&raw), false));
    }
    let env = Env::default();
    if !root.is_dir() {
        // No knowledge base here yet; do not conjure one up around a stray path.
        return Ok((env, false));
    }
    fs::write(&file, render(&env)).with_context(|| format!("writing {}", file.display()))?;
    Ok((env, true))
}

/// `key = value`, one per line. Blank lines and `#` comments are skipped, and an
/// unknown or missing key falls back to the default rather than failing: this
/// file is an override, not a schema.
fn parse(raw: &str) -> Env {
    let mut env = Env::default();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k.trim() {
            "python" => env.python = PathBuf::from(expand_tilde(v)),
            "module" => env.module = v.to_string(),
            _ => {}
        }
    }
    env
}

fn render(env: &Env) -> String {
    format!(
        "# books — how to launch the daemon.\n\
         # Written automatically; edit freely, books only ever reads it after this.\n\
         python = {}\n\
         module = {}\n",
        env.python.display(),
        env.module
    )
}

fn expand_tilde(s: &str) -> String {
    match s.strip_prefix("~/") {
        Some(rest) => match std::env::var_os("HOME") {
            Some(h) => format!("{}/{rest}", h.to_string_lossy()),
            None => s.to_string(),
        },
        None => s.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overrides_only_what_it_names() {
        let env = parse("# a comment\n\nmodule = mcp_server.other\n");
        assert_eq!(env.module, "mcp_server.other");
        assert!(env.python.ends_with("books/engine/bin/python"));
    }

    #[test]
    fn expands_tilde_in_the_interpreter_path() {
        unsafe { std::env::set_var("HOME", "/home/x") };
        assert_eq!(parse("python = ~/venv/bin/python\n").python, PathBuf::from("/home/x/venv/bin/python"));
    }

    /// A malformed line must not take the rest of the file down with it.
    #[test]
    fn skips_lines_without_an_equals_sign() {
        let env = parse("this is not a setting\nmodule = m\n");
        assert_eq!(env.module, "m");
    }
}
