//! `ci-setup save`: the job's last step, which fills what the setup step missed. The setup step leaves what it found in
//! a file, so that nobody copies its outputs.

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use clap::{Args, ValueEnum};
use serde_json::{Map, Value, json};

use crate::download::agent;
use crate::failure::{Failure, Kind};
use crate::github::Cache;
use crate::place::Places;
use crate::plan::{self, Lookup};
use crate::{CacheFailure, append_output, gitdir, join, pack, report, say, unpack, upload, usage, var, workspace};

#[derive(Args)]
pub(crate) struct Save {
    /// Which runs save: a push to the default branch, or every one but those known to be for a fork's pull request.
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
    /// What `~` in them stands for.
    pub(crate) home: String,
    /// The commit that the key is made of.
    pub(crate) sha: String,
    /// What else the key is made of, and all that says so where there is no key.
    pub(crate) prefix: String,
    /// The runner's image, for the part whose key it goes into, if the runner says which.
    pub(crate) image: String,
}

/// What the job's setup steps say of one part.
enum Said {
    Found(Found),
    /// Nothing says which key fits what is on disk, and why. That stays so for the rest of the job.
    Unclear(&'static str, String),
}

const PARTS: [&str; 2] = ["toolchain", "deps"];

/// Emptied by the runner before each job.
fn state_file(temp: &Path) -> PathBuf {
    temp.join("ci-setup-found.json")
}

/// Which job this is. The file of another one can still be there where the runner could not empty its directory.
/// `RUNNER_TRACKING_ID` is the runner's own for each job, and the only one that tells two jobs of a matrix apart.
fn this_job() -> Value {
    let names = ["GITHUB_REPOSITORY", "GITHUB_RUN_ID", "GITHUB_RUN_ATTEMPT", "GITHUB_JOB", "RUNNER_TRACKING_ID"];
    names.into_iter().map(|name| var(name).unwrap_or_default()).collect()
}

/// Leaves what was found for `save`, with what earlier setup steps of this job left of the parts that this one skipped.
/// Also when that is nothing: then there is nothing to save, and that is known. `sha` is the commit checked out now.
pub(crate) fn leave(all: Vec<Found>, sha: &str) -> Result<(), Failure> {
    let Ok(temp) = var("RUNNER_TEMP") else { return Ok(()) };
    let temp = Path::new(&temp);
    add(temp, all, sha, LOCK_WAIT).map_err(|e| Failure::new(Kind::Disk, format!("{}: {e}", state_file(temp).display())))
}

/// How long a setup step waits for the lock. Another one holds it only while it reads and writes one small file, so who
/// has it for longer is no setup step.
const LOCK_WAIT: Duration = Duration::from_secs(10);

/// `dir`, locked until it is dropped, or `None` when that takes longer than `limit`. Where the disk has no locks it isn't
/// locked: steps that run one after another don't need it.
fn locked(dir: File, limit: Duration) -> Option<File> {
    let (done, wait) = mpsc::channel();
    // Not joined: a network folder whose lock service is gone never answers, not even to a question that doesn't wait. A
    // lock that comes too late is dropped with `dir`.
    thread::spawn(move || {
        let _ = dir.lock();
        let _ = done.send(dir);
    });
    wait.recv_timeout(limit).ok()
}

fn add(temp: &Path, mut all: Vec<Found>, sha: &str, limit: Duration) -> io::Result<()> {
    fs::create_dir_all(temp)?;
    // Two setup steps at the same time would each write what the other one didn't read. Locks the directory, so that
    // no file is left.
    let lock = locked(File::open(temp)?, limit);
    if lock.is_none() {
        // What can be lost is what another setup step finds right now, and then a cache isn't saved.
        let (temp, limit) = (temp.display(), limit.as_secs());
        say::warn(&format!("another process still has a lock on {temp} after {limit} s: what this step found is written without it"));
    }
    let file = state_file(temp);
    let (mut parts, mut paths) = match earlier(&file) {
        Ok(Earlier::Parts(parts, paths)) => (parts, paths),
        Ok(Earlier::Nothing | Earlier::OtherJob) => (Vec::new(), Vec::new()),
        Err(why) => {
            let unclear = |part| Said::Unclear(part, format!("what an earlier setup step left can't be read: {why}"));
            (PARTS.map(unclear).into(), Vec::new())
        }
    };
    for found in &all {
        if !paths.contains(&found.paths) {
            paths.push(found.paths.clone());
        }
    }
    let mut state = Map::new();
    state.insert("job".to_owned(), this_job());
    state.insert("paths".to_owned(), paths.into());
    for part in PARTS {
        let before = parts.iter().position(|said| said.part() == part).map(|at| parts.swap_remove(at));
        let now = all.iter().position(|found| found.part == part).map(|at| all.swap_remove(at));
        let said = match (before, now) {
            (Some(before), now) => before.then(now, sha),
            (None, Some(now)) => Said::Found(now),
            (None, None) => continue,
        };
        state.insert(part.to_owned(), said.to_json());
    }
    // Whole or not at all: `save` and other steps read it without the lock.
    let new = temp.join(format!(".ci-setup-found-{}.json", process::id()));
    let written = fs::write(&new, Value::Object(state).to_string()).and_then(|()| fs::rename(&new, &file));
    written.inspect_err(|_| drop(fs::remove_file(&new)))
}

/// All paths that earlier setup steps of this job asked for, also where they disagree: a later one cleans the workspace,
/// and must leave them.
pub(crate) fn earlier_paths() -> Vec<String> {
    match var("RUNNER_TEMP").map(|temp| earlier(&state_file(Path::new(&temp)))) {
        Ok(Ok(Earlier::Parts(_, paths))) => paths,
        _ => Vec::new(),
    }
}

impl Said {
    fn part(&self) -> &'static str {
        match self {
            Self::Found(found) => found.part,
            Self::Unclear(part, _) => part,
        }
    }

    /// What holds after one more setup step, which found `now`, or skipped the part, and checked out `sha`.
    fn then(self, now: Option<Found>, sha: &str) -> Self {
        let Self::Found(before) = self else { return self };
        let Some(now) = now else {
            // The key says what was built only while that commit is the one in the workspace.
            if before.word == "hit" || before.sha == sha {
                return Self::Found(before);
            }
            let why = format!("its key {:?} is for {}, and a later setup step checked out another commit, {sha}", before.key, before.sha);
            return Self::Unclear(before.part, why);
        };
        let same_place = before.paths == now.paths && before.home == now.home;
        // Without a key, what it would be made of tells: the prefix, the image, and files that the commit names.
        let made_of = |found: &Found| [&found.prefix, &found.image, &found.sha].map(Clone::clone);
        let no_key = before.key.is_empty() || now.key.is_empty();
        let same_key = if no_key { made_of(&before) == made_of(&now) } else { before.key == now.key };
        if (same_place && same_key) || (before.word == "hit" && now.word == "hit") {
            return Self::Found(now);
        }
        let differ = "two setup steps of this job differ in its key, its paths or its commit, and what is there may fit neither";
        let key = |found: &Found| match found.key.as_str() {
            "" => format!("no key (prefix {:?}, image {:?}, commit {})", found.prefix, found.image, found.sha),
            key => format!("{key:?}"),
        };
        Self::Unclear(now.part, format!("{differ}: {} and then {}", key(&before), key(&now)))
    }

    fn to_json(&self) -> Value {
        match self {
            Self::Found(f) => json!({
                "found": f.word, "key": f.key, "path": f.paths, "home": f.home, "sha": f.sha, "prefix": f.prefix, "image": f.image,
            }),
            Self::Unclear(_, why) => json!({"unclear": why}),
        }
    }

    fn from_json(part: &'static str, one: &Value) -> Result<Self, String> {
        let text = |name: &str| one.get(name).and_then(Value::as_str).map(ToOwned::to_owned).ok_or_else(|| format!("no {name} for {part}"));
        if let Ok(why) = text("unclear") {
            return Ok(Self::Unclear(part, why));
        }
        let found = text("found")?;
        let word = ["hit", "partial", "miss", "failed"].into_iter().find(|word| found == *word);
        let word = word.ok_or_else(|| format!("it doesn't say how {part} went"))?;
        Ok(Self::Found(Found {
            part,
            word,
            key: text("key")?,
            paths: text("path")?,
            home: text("home")?,
            sha: text("sha")?,
            prefix: text("prefix")?,
            image: text("image")?,
        }))
    }
}

/// What is in the file.
enum Earlier {
    Nothing,
    OtherJob,
    /// What holds of each part, and all paths that were asked for.
    Parts(Vec<Said>, Vec<String>),
}

fn earlier(file: &Path) -> Result<Earlier, String> {
    let text = match fs::read_to_string(file) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Earlier::Nothing),
        read => read.map_err(|e| e.to_string())?,
    };
    let all: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    if *all.get("job").ok_or("it doesn't say which job left it")? != this_job() {
        return Ok(Earlier::OtherJob);
    }
    let paths = all.get("paths").and_then(Value::as_array).ok_or("no paths")?;
    let paths = paths.iter().map(|one| one.as_str().map(ToOwned::to_owned)).collect::<Option<_>>().ok_or("a path is no text")?;
    let parts = PARTS.into_iter().filter_map(|part| all.get(part).map(|one| Said::from_json(part, one)));
    Ok(Earlier::Parts(parts.collect::<Result<_, _>>()?, paths))
}

fn left() -> Result<Vec<Said>, Failure> {
    let file = state_file(Path::new(&var("RUNNER_TEMP")?));
    let needs = "an earlier step of this job has to be tinkworks/ci-setup, of the same release as this one";
    match earlier(&file) {
        Ok(Earlier::Parts(parts, _)) => Ok(parts),
        Ok(Earlier::Nothing) => Err(usage(format_args!("nothing says what to save: {needs}"))),
        Ok(Earlier::OtherJob) => Err(usage(format_args!("{}: another job left it: {needs}", file.display()))),
        // Another release's file may lack what this one needs.
        Err(why) => Err(usage(format_args!("{}: {why}: {needs}", file.display()))),
    }
}

/// What came of one part, and the note for the log.
type Done = (&'static str, String);

pub(crate) fn run(options: &Save, start: Instant) -> Result<(), Kind> {
    let logged = |f: Failure| {
        say::log(&f.to_string());
        f.kind
    };
    // Also in a run that saves nothing, so that a pull request shows what main would trip over. Never only a warning:
    // the workflow is wrong, and every run would save nothing.
    let parts = left().map_err(logged)?;
    if let Some(why) = held_back(options.on).map_err(logged)? {
        say::log(&format!("save: nothing is saved: {why}"));
        return parts.iter().try_for_each(|said| append_output(&format!("{}=skipped\n", said.part()))).map_err(logged);
    }
    for part in PARTS.into_iter().filter(|part| parts.iter().all(|said| said.part() != *part)) {
        say::log(&format!("{part}: not saved: no setup step of this job asked for it"));
    }
    let place = Place::read().map_err(logged)?;
    let deps_go = parts.iter().any(|said| said.part() == "deps" && matches!(place.judge(said, options.toolchain), Ok(Verdict::Save(_))));
    let trimmed = if options.trim && deps_go { place.trim() } else { Ok(()) };
    let mut result = Ok(());
    let one = |said: &Said| {
        let part = said.part();
        let saved = place.judge(said, options.toolchain).and_then(|verdict| match verdict {
            Verdict::Skip(why) => Ok(("skipped", format!("not saved: {why}"))),
            Verdict::Save(found) => if part == "deps" { trimmed.clone() } else { Ok(()) }.and_then(|()| place.save(found)),
        });
        let (word, why) = saved.as_ref().map_or_else(|f| ("failed", f.to_string()), |(word, _)| (*word, String::new()));
        (part, word, why, report(part, start, saved.map(|(_, note)| ((), note))))
    };
    let one = &one;
    let done: Vec<_> = thread::scope(|s| {
        let jobs: Vec<_> = parts.iter().map(|said| s.spawn(move || one(said))).collect();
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

/// What to do about one part.
enum Verdict<'a> {
    Skip(&'static str),
    Save(&'a Found),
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

    /// The error is that nothing says which key fits what is on disk.
    fn judge<'a>(&self, said: &'a Said, toolchain: bool) -> Result<Verdict<'a>, Failure> {
        if said.part() == "toolchain" && !toolchain {
            return Ok(Verdict::Skip("the job says not to"));
        }
        let found = match said {
            Said::Found(found) => found,
            Said::Unclear(_, why) => return Err(usage(why)),
        };
        if found.word == "hit" {
            return Ok(Verdict::Skip("it was a hit"));
        }
        if found.key.is_empty() {
            return Ok(Verdict::Skip("the setup step could not make its key"));
        }
        if self.home != Path::new(&found.home) {
            return Err(usage(format_args!("$HOME is {}, and was {} in the setup step", self.home.display(), found.home)));
        }
        Ok(Verdict::Save(found))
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

        if found.part == "toolchain" {
            whole_toolchains(&places)?;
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

/// Refuses what a restore would: a toolchain that rustup never finished. The entry could not be replaced.
fn whole_toolchains(places: &Places) -> Result<(), Failure> {
    let mut all = Vec::new();
    for top in places.tops(pack::names).map_err(|e| Failure::new(Kind::Disk, e))? {
        if let Some(parent) = top.parent().filter(|_| top.symlink_metadata().is_ok()) {
            all.extend(unpack::toolchains_at(parent, &top)?);
        }
    }
    unpack::have_rustc(&all).map_err(|why| Failure::new(Kind::Damaged, format!("{why}: every restore would refuse the entry")))
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;

    use super::*;

    /// A directory that doesn't exist yet, for the test `name`.
    fn scratch(name: &str) -> PathBuf {
        // `CARGO_TARGET_TMPDIR`, found from target/debug/deps/<test>: cargo names it only to integration tests.
        let test = env::current_exe().expect("the test's path");
        test.ancestors().nth(3).expect("target").join(format!("tmp/{name}-{}", process::id()))
    }

    fn found(part: &'static str) -> Found {
        Found {
            part,
            word: "miss",
            key: "k".to_owned(),
            paths: part.to_owned(),
            home: "/home".to_owned(),
            sha: "1".to_owned(),
            prefix: String::new(),
            image: String::new(),
        }
    }

    /// The lock had no time limit, so a process that kept one on `RUNNER_TEMP` held the job until its own timeout.
    #[test]
    fn a_lock_that_another_process_keeps_is_waited_for_only_so_long() {
        let temp = scratch("held-lock");
        fs::create_dir_all(&temp).expect("mkdir");
        let open = || File::open(&temp).expect("open");
        // As another process has it: a lock belongs to the open file, and this one is opened apart.
        let other = open();
        other.lock().expect("lock");
        assert!(locked(open(), Duration::ZERO).is_none());
        add(&temp, vec![found("deps")], "1", Duration::ZERO).expect("write");
        assert!(matches!(earlier(&state_file(&temp)), Ok(Earlier::Parts(parts, _)) if parts.len() == 1), "written all the same");
        // One that is released in time is waited for, and then held.
        other.unlock().expect("unlock");
        let lock = locked(open(), LOCK_WAIT).expect("a lock");
        assert!(open().try_lock().is_err());
        drop(lock);
        let _ = fs::remove_dir_all(&temp);
    }

    /// Each reads the file, adds its part and writes it.
    #[test]
    fn setup_steps_at_the_same_time_keep_each_others_parts() {
        let temp = scratch("same-time");
        let lost = (0..100).find(|_| {
            let _ = fs::remove_file(state_file(&temp));
            let both = Barrier::new(PARTS.len());
            thread::scope(|s| {
                for part in PARTS {
                    let (temp, both) = (&temp, &both);
                    s.spawn(move || {
                        both.wait();
                        add(temp, vec![found(part)], "1", LOCK_WAIT).expect("write");
                    });
                }
            });
            !matches!(earlier(&state_file(&temp)), Ok(Earlier::Parts(parts, paths)) if parts.len() == 2 && paths.len() == 2)
        });
        let _ = fs::remove_dir_all(&temp);
        assert_eq!(lost, None);
    }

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
