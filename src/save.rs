//! `ci-setup save`: the job's last step, which fills what the setup step missed. The setup step leaves what it found in
//! a file, so that nobody copies its outputs.

use std::env;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process;
use std::thread;
use std::time::Instant;

use clap::{Args, ValueEnum};
use serde_json::{Map, Value, json};

use crate::download::agent;
use crate::failure::{Failure, Kind};
use crate::github::Cache;
use crate::place::Places;
use crate::plan::{self, Lookup};
use crate::{CacheFailure, append_output, gitdir, join, pack, report, say, upload, usage, var, workspace};

#[derive(Args)]
pub(crate) struct Save {
    /// Which runs save: a push to the default branch, or every one but a fork's pull request.
    #[arg(long, value_name = "WHEN", default_value = "default-branch")]
    on: When,
    /// Whether to save the toolchain: `false` in a job that added a component to it.
    #[arg(long, value_name = "BOOL", default_value = "true", action = clap::ArgAction::Set)]
    toolchain: bool,
    /// Whether to run `workspace-cache trim` before the dependencies are saved.
    #[arg(long, value_name = "BOOL", default_value = "false", action = clap::ArgAction::Set)]
    trim: bool,
    /// What a cache that could not be saved does: `fail` ends with its exit code; `warn` says so and is 0.
    #[arg(long, value_name = "WHAT", default_value = "fail")]
    cache_failure: CacheFailure,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum When {
    DefaultBranch,
    Always,
}

/// What the setup step found of one part, and where it is to be saved.
#[derive(Clone)]
pub(crate) struct Found {
    pub(crate) part: &'static str,
    /// `hit`, `partial`, `miss` or `failed`.
    pub(crate) word: &'static str,
    /// Empty when GitHub's API failed.
    pub(crate) key: String,
    /// The paths as they were typed: the entry's version is made of them.
    pub(crate) paths: String,
}

/// Emptied by the runner before each job.
fn state_file(temp: &str) -> PathBuf {
    Path::new(temp).join("ci-setup-found.json")
}

/// Leaves what was found for `save`. Also when that is nothing: then there is nothing to save, and that is known.
pub(crate) fn leave(all: &[Found]) -> Result<(), Failure> {
    let Ok(temp) = var("RUNNER_TEMP") else { return Ok(()) };
    let file = state_file(&temp);
    let parts = all.iter().map(|f| (f.part.to_owned(), json!({"found": f.word, "key": f.key, "path": f.paths})));
    let text = Value::Object(parts.collect::<Map<_, _>>()).to_string();
    let written = fs::create_dir_all(&temp).and_then(|()| fs::write(&file, text));
    written.map_err(|e| Failure::new(Kind::Disk, format!("{}: {e}", file.display())))
}

fn left() -> Result<Vec<Found>, Failure> {
    let file = state_file(&var("RUNNER_TEMP")?);
    let bad = |why: String| usage(format_args!("{}: {why}", file.display()));
    let text = fs::read_to_string(&file).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => {
            usage("nothing says what to save: an earlier step of this job has to be tinkworks/ci-setup, of the same release as this one")
        }
        _ => bad(e.to_string()),
    })?;
    let all: Value = serde_json::from_str(&text).map_err(|e| bad(e.to_string()))?;
    let mut parts = Vec::new();
    for part in ["toolchain", "deps"] {
        let Some(one) = all.get(part) else { continue };
        let text = |name: &str| one.get(name).and_then(Value::as_str).ok_or_else(|| bad(format!("no {name} for {part}")));
        let word = ["hit", "partial", "miss", "failed"].into_iter().find(|word| text("found").is_ok_and(|found| found == *word));
        let word = word.ok_or_else(|| bad(format!("it doesn't say how {part} went")))?;
        parts.push(Found { part, word, key: text("key")?.to_owned(), paths: text("path")?.to_owned() });
    }
    Ok(parts)
}

/// What came of one part, and the note for the log.
type Done = (&'static str, String);

pub(crate) fn run(options: &Save, start: Instant) -> Result<(), Kind> {
    let logged = |f: Failure| {
        say::log(&f.to_string());
        f.kind
    };
    // Also in a run that saves nothing, so that a pull request shows what main would trip over.
    let parts = left().map_err(logged)?;
    if let Some(why) = held_back(options.on).map_err(logged)? {
        say::log(&format!("save: nothing is saved: {why}"));
        return parts.iter().try_for_each(|found| append_output(&format!("{}=skipped\n", found.part))).map_err(logged);
    }
    let place = Place::read().map_err(logged)?;
    let skipped = |found: &Found| match (found.word, found.part) {
        ("hit", _) => Some("it was a hit"),
        (_, "toolchain") if !options.toolchain => Some("the job says not to"),
        _ if found.key.is_empty() => Some("the setup step could not make its key"),
        _ => None,
    };
    let trimmed =
        if options.trim && parts.iter().any(|found| found.part == "deps" && skipped(found).is_none()) { place.trim() } else { Ok(()) };
    let mut result = Ok(());
    let one = |found: &Found| {
        let saved = match skipped(found) {
            Some(why) => Ok(("skipped", format!("not saved: {why}"))),
            None if found.part == "deps" => trimmed.clone().and_then(|()| place.save(found)),
            None => place.save(found),
        };
        let (word, why) = saved.as_ref().map_or_else(|f| ("failed", f.to_string()), |(word, _)| (*word, String::new()));
        (found.part, word, why, report(found.part, start, saved.map(|(_, note)| ((), note))))
    };
    let one = &one;
    let done: Vec<_> = thread::scope(|s| {
        let jobs: Vec<_> = parts.iter().map(|found| s.spawn(move || one(found))).collect();
        jobs.into_iter().map(join).collect()
    });
    for (part, word, why, saved) in done {
        // The job's own work is done by now: whatever went wrong, only a cache is missing.
        if saved.is_err() && options.cache_failure == CacheFailure::Warn {
            say::warn(&format!("the {part} cache was not saved: {why}"));
        } else {
            result = result.and(saved);
        }
        result = result.and(append_output(&format!("{part}={word}\n")).map_err(logged));
    }
    result
}

/// Why this run doesn't save, if it doesn't.
fn held_back(on: When) -> Result<Option<String>, Failure> {
    let event = var("GITHUB_EVENT_NAME")?;
    let payload = || {
        let file = var("GITHUB_EVENT_PATH")?;
        let bad = |why: String| usage(format_args!("{file}: {why}"));
        let text = fs::read(&file).map_err(|e| bad(e.to_string()))?;
        serde_json::from_slice::<Value>(&text).map_err(|e| bad(e.to_string()))
    };
    if on == When::Always {
        return Ok(strangers(&payload()?, &var("GITHUB_REPOSITORY")?).map(ToOwned::to_owned));
    }
    if event != "push" {
        return Ok(Some(format!("this run is for {event}, not for a push to the default branch")));
    }
    let payload = payload()?;
    let Some(branch) = payload.pointer("/repository/default_branch").and_then(Value::as_str) else {
        return Err(usage("the event doesn't name the default branch"));
    };
    let pushed = var("GITHUB_REF")?;
    Ok((pushed != format!("refs/heads/{branch}")).then(|| format!("this run is for {pushed}, not for a push to {branch}")))
}

/// Why this run's code may be a stranger's, if it may. Such a run can write to the default branch's caches
/// (`pull_request_target`, `workflow_run`), and what it leaves there runs in every later job.
fn strangers(payload: &Value, repo: &str) -> Option<&'static str> {
    // A deleted fork has no repository any more.
    let ours =
        |from: Option<&Value>| from.and_then(|r| r.get("full_name")).and_then(Value::as_str).is_some_and(|n| n.eq_ignore_ascii_case(repo));
    if payload.get("pull_request").is_some_and(|pull| !ours(pull.pointer("/head/repo"))) {
        return Some("this run is for a fork's pull request");
    }
    if payload.get("workflow_run").is_some_and(|run| !ours(run.get("head_repository"))) {
        return Some("this run follows a fork's");
    }
    payload.pointer("/issue/pull_request").map(|_| "this run is for a comment on a pull request, which may be a fork's")
}

/// The machine, and the service to save to.
struct Place {
    home: PathBuf,
    workspace: PathBuf,
    temp: PathBuf,
    url: String,
    token: String,
}

/// Deleted however it ends.
struct Archive(PathBuf);

impl Drop for Archive {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

impl Place {
    fn read() -> Result<Self, Failure> {
        Ok(Self {
            home: var("HOME")?.into(),
            workspace: var("GITHUB_WORKSPACE")?.into(),
            temp: var("RUNNER_TEMP")?.into(),
            url: var("ACTIONS_RESULTS_URL")?,
            token: var("ACTIONS_RUNTIME_TOKEN")?,
        })
    }

    fn trim(&self) -> Result<(), Failure> {
        let failed = |why: String| Failure::new(Kind::Prune, format!("trimming the target directory: {why}"));
        env::set_current_dir(&self.workspace).map_err(|e| failed(format!("{}: {e}", self.workspace.display())))?;
        if workspace::trim() == 0 { Ok(()) } else { Err(failed("it failed, and the log above says why".to_owned())) }
    }

    /// The archive is whole before the service hears of it: a key that was asked for and never filled is taken.
    fn save(&self, found: &Found) -> Result<Done, Failure> {
        let lines = plan::path_lines(&found.paths);
        let places = Places::parse(&lines, &self.home, &self.workspace).map_err(usage)?;
        places.avoid(&gitdir::dirs(&self.workspace), gitdir::real).map_err(usage)?;
        let agent = agent();
        let cache = Cache { agent: &agent, url: &self.url, token: &self.token };
        let entry = Lookup { key: found.key.clone(), fallbacks: Vec::new(), version: plan::cache_version(&lines) };
        // The service also takes a key as the start of a longer one.
        if cache.find(&entry)?.is_some_and(|there| there.key.eq_ignore_ascii_case(&entry.key)) {
            return Ok(("exists", format!("not saved: {} is there already", entry.key)));
        }

        let archive = Archive(self.temp.join(format!(".ci-setup-{}-{}.tar.zst", found.part, process::id())));
        let disk = |e: io::Error| Failure::new(Kind::Disk, format!("{}: {e}", archive.0.display()));
        let file = OpenOptions::new().read(true).write(true).create_new(true).open(&archive.0).map_err(disk)?;
        let failed = |f: Failure| Failure::new(f.kind, format!("packing {}: {f}", entry.key));
        pack::pack(&places, &self.workspace, &file).map_err(failed)?;
        let size = file.metadata().map_err(disk)?.len();

        let Some(url) = cache.reserve(&entry)? else {
            return Ok(("exists", format!("not saved: {} is there already, or another job is saving it", entry.key)));
        };
        let failed = |why| Failure::new(Kind::Cache, format!("uploading {}: {why}", entry.key));
        upload::send(&agent, &url, &file, size).map_err(failed)?;
        cache.finish(&entry, size)?;
        Ok(("saved", format!("saved: {}, {} MB", entry.key, size.div_ceil(1_000_000))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_a_strangers_run() {
        let from = |name: &str| json!({"full_name": name});
        for (payload, may_be) in [
            (json!({"ref": "refs/heads/main"}), false),
            (json!({"pull_request": {"head": {"repo": from("Owner/App")}}}), false),
            (json!({"pull_request": {"head": {"repo": from("stranger/app")}}}), true),
            (json!({"pull_request": {"head": {"repo": null}}}), true),
            (json!({"workflow_run": {"head_repository": from("owner/app")}}), false),
            (json!({"workflow_run": {"head_repository": from("stranger/app")}}), true),
            (json!({"issue": {"pull_request": {}}}), true),
            (json!({"issue": {"number": 1}}), false),
        ] {
            assert_eq!(strangers(&payload, "owner/app").is_some(), may_be, "{payload}");
        }
    }
}
