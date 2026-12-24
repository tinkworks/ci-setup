//! `ci-setup base [COMMIT]`: the commit that a check of a change compares with, as a full id on stdout. The port of the
//! choice in rust-build's `scripts/ci/repo-rules.sh` and `lock-rules.sh`.

use std::io::{self, Write as _};
use std::process::{Command, Stdio};

use crate::failure::{Failure, Kind};
use crate::say;

/// Prints the id of `given`, else of `HEAD`'s first parent, else (a repository's first commit) of `HEAD` itself.
pub(crate) fn run(given: Option<&str>) -> Result<(), Kind> {
    let printed = pick(given).and_then(|id| {
        let mut out = io::stdout().lock();
        writeln!(out, "{id}").and_then(|()| out.flush()).map_err(|e| Failure::new(Kind::Disk, format!("stdout: {e}")))
    });
    printed.map_err(|why| {
        say::log(&format!("base: {why}"));
        why.kind
    })
}

fn pick(given: Option<&str>) -> Result<String, Failure> {
    if let Some(commit) = given {
        return id(commit);
    }
    // Only the commit itself tells a first commit from a shallow clone's oldest one: git hides the parent it didn't fetch.
    if !has_parent(&git(&["cat-file", "commit", "HEAD"])?) {
        say::log("base: HEAD is the repository's first commit, so it is compared with itself");
        return id("HEAD");
    }
    id("HEAD^1").map_err(|why| {
        Failure::new(why.kind, format!("HEAD has a parent that isn't here: fetch at least two commits (`fetch-depth: 2`). {why}"))
    })
}

/// Whether a commit names a parent in its header, which ends at the first empty line. The message can say anything.
fn has_parent(commit: &[u8]) -> bool {
    commit.split(|&b| b == b'\n').take_while(|line| !line.is_empty()).any(|line| line.starts_with(b"parent "))
}

/// The full id of one commit. A tag gives the commit it is on.
fn id(commit: &str) -> Result<String, Failure> {
    let out = git(&["rev-parse", "--verify", "--end-of-options", &format!("{commit}^{{commit}}")])?;
    let id = String::from_utf8_lossy(&out).trim().to_owned();
    // For `^main`, git answers `^<id>`: what to leave out, not a commit.
    if matches!(id.len(), 40 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(id)
    } else {
        Err(Failure::new(Kind::Code, format!("`{commit}` is not one commit")))
    }
}

/// What git prints in the current directory.
fn git(args: &[&str]) -> Result<Vec<u8>, Failure> {
    let mut git = Command::new("git");
    git.args(args).stdin(Stdio::null()).env("GIT_TERMINAL_PROMPT", "0").env_remove("ACTIONS_RUNTIME_TOKEN").env_remove("GITHUB_TOKEN");
    let failed = |why: String| Failure::new(Kind::Code, format!("git {}: {why}", args.join(" ")));
    let out = git.output().map_err(|e| failed(e.to_string()))?;
    if out.status.success() { Ok(out.stdout) } else { Err(failed(String::from_utf8_lossy(&out.stderr).trim().to_owned())) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_header_names_a_parent() {
        for (commit, want) in [
            ("tree 1\nparent 2\nauthor a\n\none\n", true),
            ("tree 1\nparent 2\nparent 3\nauthor a\n\none\n", true),
            ("tree 1\nauthor a\n\none\n\nparent 2\n", false),
            ("tree 1\nauthor a\n\nparent 2\n", false),
            ("tree 1\nauthor a\ngpgsig x\n parent 2\n\none\n", false),
        ] {
            assert_eq!(has_parent(commit.as_bytes()), want, "{commit:?}");
        }
    }
}
