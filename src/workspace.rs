//! `ci-setup workspace-cache pack|unpack <dir> | trim`: the workspace members' build artifacts,
//! cached per main commit, the port of rust-build's `workspace-cache.sh`.
//!
//! The dependencies' entry is saved once per `Cargo.lock`, so a job that restores only that would
//! rebuild every workspace crate even when it changed one. `pack` keeps the members' artifacts in
//! both cargo layouts, read from the directory rather than cargo's version: up to 1.99
//! `<profile>/.fingerprint/<name>-<hash>`, `<profile>/build/<name>-<hash>` and
//! `<profile>/deps/(lib)?<name>-<hash>[.ext]`; from 1.100 `<profile>/build/<package>/<16 hex>/`
//! (a profile is `<profile>` or `<triple>/<profile>`) from every profile directory, with the
//! checkout's file list. `unpack` extracts them and dates each tracked file whose content is the
//! one the entry was built from to 2000-01-01, leaving changed and new files at the checkout's
//! time, so cargo rebuilds only what they feed; a changed manifest, lockfile, `.cargo/` or
//! toolchain extracts and dates nothing. That is incremental cargo's own contract: a build script
//! must declare what it reads. One step past it (#92): a package that has a build script or is a
//! proc-macro and holds a change no unit of the entry records as an input keeps all its files at
//! the checkout's time, so cargo builds it and what uses it again. The entry
//! is extracted by the main restore's rules (`unpack::Stage`): no name and no link leads out of the
//! target dir or into git's. `trim` removes the members' artifacts and everything else cargo's
//! dependencies are not, so the dependencies' entry is saved clean.
//!
//! Exit codes are this step's own, as `recover`'s are its command's: 0 is done (including no entry
//! to unpack, a manifest fallback and no target dir to trim), 1 is an operational failure (no
//! artifacts to pack, `cargo metadata` or git failed, an I/O error), 2 is bad usage, found by clap
//! or the `--tool` refusal in `main` before anything is touched.

use std::collections::{BTreeSet, HashSet};
use std::env;
use std::fs::{self, File, FileTimes};
use std::io::{self, BufReader, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tar::{Archive, Builder, EntryType, Header};

use crate::gitdir;
use crate::place::{Places, normal};
use crate::say;
use crate::unpack::Stage;

/// Before any artifact: 2000-01-01 UTC, as the script dated unchanged files.
const OLD: u64 = 946_684_800;

/// What `workspace-cache` was asked to do.
pub(crate) enum Action {
    /// Pack the members' artifacts and the file list into this directory.
    Pack(PathBuf),
    /// Restore the entry in this directory, if there is one.
    Unpack(PathBuf),
    /// Remove the members' artifacts and all else but the dependencies from the target dir.
    Trim,
}

/// Runs `workspace-cache` and gives its exit code: 0 done, 1 an operational failure.
pub(crate) fn run(action: Action) -> ExitCode {
    ExitCode::from(match action {
        Action::Pack(dir) => pack(&dir),
        Action::Unpack(dir) => unpack(&dir),
        Action::Trim => trim(),
    })
}

/// The target dir: `$CARGO_TARGET_DIR`, else `target`, against the current directory, as the
/// script had it (unlike `--cap`'s, which resolves against the git root). An empty variable is
/// none, as in the script's `${CARGO_TARGET_DIR:-target}`.
fn target_dir() -> PathBuf {
    env::var_os("CARGO_TARGET_DIR").filter(|dir| !dir.is_empty()).map_or_else(|| PathBuf::from("target"), PathBuf::from)
}

fn is_hash(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A real directory, not a symlink to one: a walk never descends into a symlinked dir.
fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// The entries of a dir, in path order. Empty when it cannot be read.
fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<_> = fs::read_dir(dir).into_iter().flatten().flatten().map(|entry| entry.path()).collect();
    paths.sort();
    paths
}

fn real_dirs(dir: &Path) -> Vec<PathBuf> {
    entries(dir).into_iter().filter(|path| is_real_dir(path)).collect()
}

/// Whether a profile dir holds a unit of cargo 1.100's layout:
/// `build/<package>/<16 hex>/fingerprint`, a real directory, as the script's `find` required.
fn is_new_profile(profile: &Path) -> bool {
    real_dirs(&profile.join("build")).iter().any(|package| {
        real_dirs(package)
            .iter()
            .any(|unit| unit.file_name().is_some_and(|name| name.to_str().is_some_and(is_hash)) && is_real_dir(&unit.join("fingerprint")))
    })
}

/// Whether a profile dir is one of cargo up to 1.99's layout, marked by a `.fingerprint` directory
/// in it, as the script's `find . -name .fingerprint` required.
fn is_old_profile(profile: &Path) -> bool {
    is_real_dir(&profile.join(".fingerprint"))
}

/// The profile dirs under the target, relative to it: `<profile>` and `<triple>/<profile>`, found
/// by a `.fingerprint` dir or a fingerprint at `build/<package>/<16 hex>/fingerprint`, never
/// descending a symlinked dir.
fn profiles(target: &Path) -> Vec<PathBuf> {
    let mut found = BTreeSet::new();
    for level1 in real_dirs(target) {
        let mut candidates = Vec::new();
        if let Ok(rel) = level1.strip_prefix(target) {
            candidates.push(rel.to_owned());
        }
        for level2 in real_dirs(&level1) {
            if let Ok(rel) = level2.strip_prefix(target) {
                candidates.push(rel.to_owned());
            }
        }
        for rel in candidates {
            let profile = target.join(&rel);
            if is_old_profile(&profile) || is_new_profile(&profile) {
                found.insert(rel);
            }
        }
    }
    found.into_iter().collect()
}

/// The workspace members' names, from `cargo metadata --no-deps`, sorted and deduplicated:
/// `packages` for cargo 1.100's `build/<package>/<hash>` directories, and `old` for the names cargo
/// up to 1.99 puts before the hash in `.fingerprint/`, `build/` and `deps/` (package names,
/// package names with underscores, and target names with underscores). A cargo that is missing,
/// fails or answers no JSON is an error, found before anything is deleted or packed.
struct Members {
    packages: BTreeSet<String>,
    old: BTreeSet<String>,
}

fn metadata() -> Result<serde_json::Value, String> {
    let mut cargo = Command::new("cargo");
    cargo.args(["metadata", "--no-deps", "--format-version", "1", "--offline"]).stdin(Stdio::null());
    cargo.env_remove("ACTIONS_RUNTIME_TOKEN").env_remove("GITHUB_TOKEN");
    let out = cargo.output().map_err(|e| format!("cargo metadata: {e}"))?;
    if !out.status.success() {
        return Err(format!("cargo metadata: {}: {}", out.status, String::from_utf8_lossy(&out.stderr).trim()));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("cargo metadata: {e}"))
}

fn member_names() -> Result<Members, String> {
    let value = metadata()?;
    let packages = value.get("packages").and_then(serde_json::Value::as_array).ok_or("cargo metadata: no packages")?;
    let mut members = Members { packages: BTreeSet::new(), old: BTreeSet::new() };
    for package in packages {
        if let Some(name) = package.get("name").and_then(serde_json::Value::as_str) {
            members.packages.insert(name.to_owned());
            members.old.insert(name.to_owned());
            members.old.insert(name.replace('-', "_"));
        }
        if let Some(targets) = package.get("targets").and_then(serde_json::Value::as_array) {
            for target in targets {
                if let Some(name) = target.get("name").and_then(serde_json::Value::as_str) {
                    members.old.insert(name.replace('-', "_"));
                }
            }
        }
    }
    Ok(members)
}

/// Whether an entry directly in `.fingerprint/`, `build/` or `deps/` is a member's in cargo up to
/// 1.99's layout: `<name>-<16 hex>`, with an optional `lib` prefix and one lowercase extension in
/// `deps/`, the whole name an exact member name so `demo-corex` is kept out by construction.
fn old_entry(name: &str, names: &Members, deps: bool) -> bool {
    let stem = if deps {
        match name.split_once('.') {
            Some((stem, ext)) if !ext.is_empty() && ext.bytes().all(|b| b.is_ascii_lowercase()) => stem,
            Some(_) => return false,
            None => name,
        }
    } else {
        if name.contains('.') {
            return false;
        }
        name
    };
    let Some((base, hash)) = stem.rsplit_once('-') else { return false };
    is_hash(hash) && (names.old.contains(base) || (deps && base.strip_prefix("lib").is_some_and(|base| names.old.contains(base))))
}

/// The members' entries, relative to the target: in each profile, cargo 1.100's
/// `build/<package>/<16 hex>` directories and cargo up to 1.99's `.fingerprint/<name>-<hash>`,
/// `build/<name>-<hash>` and `deps/(lib)?<name>-<hash>[.ext]` entries, both named exactly.
fn member_units(target: &Path, names: &Members) -> Vec<PathBuf> {
    let mut units = BTreeSet::new();
    for profile in profiles(target) {
        let dir = target.join(&profile);
        let build = profile.join("build");
        for package in real_dirs(&dir.join("build")) {
            let Some(name) = package.file_name().and_then(|name| name.to_str()) else { continue };
            if !names.packages.contains(name) {
                continue;
            }
            for unit in real_dirs(&package) {
                if unit.file_name().is_some_and(|n| n.to_str().is_some_and(is_hash)) {
                    units.insert(build.join(name).join(unit.file_name().expect("a name")));
                }
            }
        }
        for (sub, deps) in [(".fingerprint", false), ("build", false), ("deps", true)] {
            for path in entries(&dir.join(sub)) {
                if path.file_name().and_then(|n| n.to_str()).is_some_and(|n| old_entry(n, names, deps)) {
                    units.insert(profile.join(sub).join(path.file_name().expect("a name")));
                }
            }
        }
    }
    units.into_iter().collect()
}

/// Runs git in the current directory and gives its stdout as lines. A failure is an error, found
/// before anything is deleted or extracted.
fn git_lines(args: &[&str]) -> Result<Vec<String>, String> {
    let mut git = Command::new("git");
    git.args(args).stdin(Stdio::null()).env("GIT_TERMINAL_PROMPT", "0").env_remove("ACTIONS_RUNTIME_TOKEN").env_remove("GITHUB_TOKEN");
    let out = git.output().map_err(|e| format!("git {}: {e}", args.join(" ")))?;
    if !out.status.success() {
        return Err(format!("git {}: {}: {}", args.join(" "), out.status, String::from_utf8_lossy(&out.stderr).trim()));
    }
    let text = String::from_utf8(out.stdout).map_err(|e| format!("git {}: {e}", args.join(" ")))?;
    Ok(text.lines().map(ToOwned::to_owned).collect())
}

/// The path of a `git ls-files -s` line: the text after its first tab, or the line itself.
fn path_of(line: &str) -> &str {
    line.split_once('\t').map_or(line, |(_, path)| path)
}

/// Removes a path itself: a real directory and what is in it (the links in it are unlinked, never
/// followed), anything else as a file.
fn remove_path(path: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let removed = if meta.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) };
    removed.map_err(|e| format!("{}: {e}", path.display()))
}

/// Bytes in a file or a tree, without following symlinks.
fn size_of(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else { return 0 };
    if !meta.is_dir() {
        return meta.len();
    }
    entries(path).iter().map(|entry| size_of(entry)).sum()
}

fn fail(what: impl std::fmt::Display) -> u8 {
    say::log(&format!("workspace-cache: {what}"));
    1
}

/// `pack <dir>`: the members' artifacts in every profile, and the index minus the worktree's own
/// changes, which no blob names. The pax `mtime` keeps sub-second times: truncated, an artifact
/// could look older than a dependency built in the same second, and cargo would rebuild it.
fn pack(dir: &Path) -> u8 {
    let target = target_dir();
    // Cargo and git are understood before anything is deleted or packed.
    let names = match member_names() {
        Ok(names) => names,
        Err(e) => return fail(e),
    };
    let units = member_units(&target, &names);
    let (index, modified) = match (git_lines(&["ls-files", "-s"]), git_lines(&["ls-files", "-m"])) {
        (Ok(index), Ok(modified)) => (index, modified),
        (Err(e), _) | (_, Err(e)) => return fail(e),
    };
    if let Err(e) = fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display())) {
        return fail(e);
    }
    for name in ["files", "ws.tar"] {
        let path = dir.join(name);
        if fs::symlink_metadata(&path).is_ok()
            && let Err(e) = remove_path(&path)
        {
            return fail(e);
        }
    }
    if units.is_empty() {
        return fail(format!("no workspace artifacts under {}", target.display()));
    }
    let tar_path = dir.join("ws.tar");
    let file = match File::create(&tar_path) {
        Ok(file) => file,
        Err(e) => return fail(format!("{}: {e}", tar_path.display())),
    };
    let mut stored = Vec::new();
    for unit in &units {
        if let Err(e) = collect_tree(&target, unit, &mut stored) {
            return fail(e);
        }
    }
    let mut builder = Builder::new(file);
    for rel in &stored {
        if let Err(e) = append_entry(&mut builder, &target, rel) {
            return fail(e);
        }
    }
    if let Err(e) = builder.into_inner().map_err(|e| format!("{}: {e}", tar_path.display())) {
        return fail(e);
    }
    let bytes = match fs::metadata(&tar_path) {
        Ok(meta) => meta.len(),
        Err(e) => return fail(format!("{}: {e}", tar_path.display())),
    };
    let edited: HashSet<&str> = modified.iter().map(String::as_str).collect();
    let mut files = String::new();
    for line in &index {
        if !edited.contains(path_of(line)) {
            files.push_str(line);
            files.push('\n');
        }
    }
    if let Err(e) = fs::write(dir.join("files"), files).map_err(|e| format!("{}: {e}", dir.join("files").display())) {
        return fail(e);
    }
    say::log(&format!("workspace-cache: packed {} entries, {bytes} bytes", units.len()));
    0
}

/// Every path of a unit's tree, the unit itself first, never descending a symlinked dir. A symlink
/// is an entry of its own, as `tar` stored it.
fn collect_tree(target: &Path, rel: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    out.push(rel.to_owned());
    let abs = target.join(rel);
    let meta = fs::symlink_metadata(&abs).map_err(|e| format!("{}: {e}", abs.display()))?;
    if meta.is_dir() {
        let read = fs::read_dir(&abs).map_err(|e| format!("{}: {e}", abs.display()))?;
        let mut children = Vec::new();
        for child in read {
            children.push(child.map_err(|e| format!("{}: {e}", abs.display()))?.path());
        }
        children.sort();
        for child in children {
            let name = child.file_name().ok_or_else(|| format!("{}: no file name", child.display()))?;
            collect_tree(target, &rel.join(name), out)?;
        }
    }
    Ok(())
}

/// One entry of `ws.tar`, its path relative to the target: mode, owner and size from the file's
/// metadata, the header's `mtime` in whole seconds and a pax `mtime` extension with the fraction.
/// tar 0.4.46 has no `Header::new_pax`; the pax format's header is the ustar one
/// `append_pax_extensions` itself writes, which is what is used here.
fn append_entry(builder: &mut Builder<File>, target: &Path, rel: &Path) -> Result<(), String> {
    let abs = target.join(rel);
    let disk = |e: io::Error| format!("{}: {e}", abs.display());
    let meta = fs::symlink_metadata(&abs).map_err(disk)?;
    let when = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).unwrap_or_default();
    let mut header = Header::new_ustar();
    header.set_metadata(&meta);
    header.set_mtime(when.as_secs());
    let kind = meta.file_type();
    if kind.is_symlink() {
        header.set_entry_type(EntryType::Symlink);
        let link = fs::read_link(&abs).map_err(disk)?;
        header.set_link_name(&link).map_err(disk)?;
    } else if kind.is_dir() {
        header.set_entry_type(EntryType::Directory);
        header.set_size(0);
    } else if kind.is_file() {
        header.set_entry_type(EntryType::Regular);
        header.set_size(meta.len());
    } else {
        return Err(format!("{}: not a file, directory or symlink", abs.display()));
    }
    let pax = format!("{}.{:09}", when.as_secs(), when.subsec_nanos());
    builder.append_pax_extensions([("mtime", pax.as_bytes())]).map_err(|e| format!("{}: {e}", abs.display()))?;
    if kind.is_file() {
        let file = File::open(&abs).map_err(disk)?;
        builder.append_data(&mut header, rel, file)
    } else {
        builder.append_data(&mut header, rel, io::empty())
    }
    .map_err(|e| format!("{}: {e}", abs.display()))
}

/// `unpack <dir>`: nothing without an entry, and nothing when a manifest, the lockfile, `.cargo/`
/// or the toolchain changed; else the artifacts, and old dates on the files that did not change,
/// but for the files of a package that has a build script or is a proc-macro and holds a change
/// no unit records as an input.
fn unpack(dir: &Path) -> u8 {
    let tar_path = dir.join("ws.tar");
    let files_path = dir.join("files");
    if !tar_path.is_file() || !files_path.is_file() {
        say::log("workspace-cache: no entry; the workspace builds in full");
        return 0;
    }
    let entry = match fs::read_to_string(&files_path) {
        Ok(text) => text.lines().map(ToOwned::to_owned).collect::<Vec<_>>(),
        Err(e) => return fail(format!("{}: {e}", files_path.display())),
    };
    let cwd = match env::current_dir() {
        Ok(cwd) => cwd,
        Err(e) => return fail(format!("the current directory: {e}")),
    };
    let target = target_dir();
    // Git is understood before anything is extracted or dated. A file git doesn't track is in
    // neither commit and is never dated: it keeps its own time, the side cargo rebuilds on, and an
    // untracked `Cargo.lock` is cargo's to resolve (its units' hashes carry the versions).
    let lists = [&["ls-files", "-s"][..], &["ls-files", "-m"], &["ls-files"]];
    let [now, edited, tracked] = match lists.map(git_lines) {
        [Ok(now), Ok(edited), Ok(tracked)] => [now, edited, tracked],
        [Err(e), ..] | [_, Err(e), _] | [.., Err(e)] => return fail(e),
    };
    let changed = changed_paths(&entry, &now, &edited);
    if changed.iter().any(|path| manifest_change(path)) {
        say::log("workspace-cache: a manifest, the lockfile, .cargo/ or the toolchain changed; the workspace builds in full");
        return 0;
    }
    // Beyond cargo's contract (#92): a build script or a proc-macro may read a file it doesn't
    // declare. When such a package holds a change no unit records, none of its files is dated, so
    // cargo builds it, runs its build script and builds what uses it again; the rest is reused.
    let mut layout = None;
    let mut kept = BTreeSet::new();
    if !changed.is_empty() {
        let found = metadata().and_then(|value| Layout::of(&value)).and_then(|found| Ok((recorded_inputs(&tar_path, &found)?, found)));
        let (inputs, found) = match found {
            Ok(found) => found,
            Err(e) => return fail(e),
        };
        let unknown = changed.iter().map(|path| (path, normal(&cwd.join(path)))).filter(|(_, abs)| !traced(abs, &inputs));
        for (path, abs) in unknown {
            if let Some(package) = found.owner(&abs).filter(|package| package.runs_code)
                && kept.insert(package.dir.clone())
            {
                say::log(&format!(
                    "workspace-cache: {path} differs from the entry's commit and no unit records it, in {}, which has a build script or is a proc-macro: its files keep the checkout's time",
                    package.name
                ));
            }
        }
        layout = Some(found);
    }
    if let Err(e) = extract(&cwd, &tar_path, &target) {
        return fail(e);
    }
    let old = UNIX_EPOCH + Duration::from_secs(OLD);
    let changed: HashSet<&str> = changed.iter().map(String::as_str).collect();
    let in_kept = |path: &str| {
        layout.as_ref().and_then(|layout| layout.owner(&normal(&cwd.join(path)))).is_some_and(|package| kept.contains(&package.dir))
    };
    for path in &tracked {
        if changed.contains(path.as_str()) || (!kept.is_empty() && in_kept(path)) {
            continue;
        }
        let file = Path::new(path);
        // A symlinked tracked file is skipped: std cannot set a link's own times, and leaving it
        // at the checkout's time is the safe direction (cargo rebuilds what it feeds).
        if !fs::symlink_metadata(file).is_ok_and(|meta| meta.is_file()) {
            continue;
        }
        if let Err(e) = set_modified(file, old) {
            return fail(e);
        }
    }
    say::log(&format!("workspace-cache: restored; {} files differ from the entry's commit", changed.len()));
    0
}

/// Where cargo puts the paths a unit records: rustc runs in the workspace root, so its dep-info's
/// relative paths start there, and a build script's `rerun-if-changed` paths start at its package.
struct Layout {
    root: PathBuf,
    packages: Vec<Package>,
}

/// A workspace member: its name, its directory, and whether it runs code of its own while it is
/// built (a build script or a proc-macro).
struct Package {
    name: String,
    dir: PathBuf,
    runs_code: bool,
}

impl Layout {
    fn of(metadata: &serde_json::Value) -> Result<Self, String> {
        let root = metadata.get("workspace_root").and_then(serde_json::Value::as_str).ok_or("cargo metadata: no workspace_root")?;
        let mut packages = Vec::new();
        for package in metadata.get("packages").and_then(serde_json::Value::as_array).ok_or("cargo metadata: no packages")? {
            let name = package.get("name").and_then(serde_json::Value::as_str);
            let manifest = package.get("manifest_path").and_then(serde_json::Value::as_str);
            let mut kinds = package
                .get("targets")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|target| target.get("kind")?.as_array())
                .flatten()
                .filter_map(serde_json::Value::as_str);
            let runs_code = kinds.any(|kind| kind == "custom-build" || kind == "proc-macro");
            if let (Some(name), Some(dir)) = (name, manifest.and_then(|path| Path::new(path).parent())) {
                packages.push(Package { name: name.to_owned(), dir: normal(dir), runs_code });
            }
        }
        Ok(Self { root: normal(Path::new(root)), packages })
    }

    fn package(&self, name: &str) -> Option<&Package> {
        self.packages.iter().find(|package| package.name == name)
    }

    /// The package a path belongs to: the innermost one whose directory holds it, as cargo
    /// packages a nested member's files with that member only.
    fn owner(&self, path: &Path) -> Option<&Package> {
        self.packages.iter().filter(|package| path.starts_with(&package.dir)).max_by_key(|package| package.dir.components().count())
    }
}

/// The inputs the entry's units record, as absolute paths: each rustc dep-info's sources and each
/// build script's `rerun-if-changed` paths, from its fingerprint. A path the layout can't place,
/// or a dep-info that isn't rustc's own, adds nothing, so the doubt falls on building in full.
fn recorded_inputs(tar_path: &Path, layout: &Layout) -> Result<Vec<PathBuf>, String> {
    let disk = |e: io::Error| format!("{}: {e}", tar_path.display());
    let mut archive = Archive::new(BufReader::new(File::open(tar_path).map_err(disk)?));
    let mut inputs = Vec::new();
    for entry in archive.entries().map_err(disk)? {
        let mut entry = entry.map_err(disk)?;
        if entry.header().entry_type() != EntryType::Regular {
            continue;
        }
        let path = entry.path().map_err(disk)?.into_owned();
        let dep_info = path.extension().is_some_and(|ext| ext == "d");
        let package = fingerprint_package(&path).filter(|_| path.extension().is_some_and(|ext| ext == "json"));
        if !dep_info && package.is_none() {
            continue;
        }
        // Dep-info and fingerprints are small; a large one is not cargo's.
        let mut text = String::new();
        if (&mut entry).take(1 << 24).read_to_string(&mut text).is_err() {
            continue;
        }
        if dep_info {
            inputs.extend(dep_info_sources(&text, &path).into_iter().map(|source| normal(&layout.root.join(source))));
        } else if let Some(member) = package.and_then(|name| layout.package(&name)) {
            inputs.extend(rerun_if_changed(&text).into_iter().map(|source| normal(&member.dir.join(source))));
        }
    }
    Ok(inputs)
}

/// Whether a path is a recorded input or in one: `rerun-if-changed` on a directory covers what is in it.
fn traced(path: &Path, inputs: &[PathBuf]) -> bool {
    inputs.iter().any(|input| path.starts_with(input))
}

/// The sources of a rustc dep-info file (`out: src/lib.rs src/a.rs`, a space escaped as `\ `), or
/// none unless its first rule names the file itself at `own`, as rustc's always does: a `.d` a
/// build script left in `OUT_DIR` (a C compiler's) lists files cargo doesn't watch.
fn dep_info_sources(text: &str, own: &Path) -> Vec<String> {
    let mut sources = Vec::new();
    let mut first = true;
    for line in text.lines().filter(|line| !line.trim().is_empty() && !line.starts_with('#')) {
        let words = make_words(line);
        let Some(colon) = words.iter().position(|word| word.ends_with(':')) else { continue };
        if first {
            let out = words[0].trim_end_matches(':');
            if colon != 0 || !Path::new(out).ends_with(own) {
                return Vec::new();
            }
            first = false;
        }
        sources.extend(words.into_iter().skip(colon + 1));
    }
    sources
}

/// A line of a makefile rule split at its spaces, `\ ` being a space in a name.
fn make_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&' ') => word.push(chars.next().unwrap_or(' ')),
            ' ' | '\t' => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            c => word.push(c),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// The package a fingerprint file belongs to: `.fingerprint/<package>-<16 hex>/…` up to cargo 1.99,
/// `build/<package>/<16 hex>/fingerprint/…` from 1.100.
fn fingerprint_package(path: &Path) -> Option<String> {
    let parts: Vec<&str> = path.components().filter_map(|part| part.as_os_str().to_str()).collect();
    parts
        .windows(2)
        .find_map(|pair| match pair {
            [".fingerprint", unit] => unit.rsplit_once('-').filter(|(_, hash)| is_hash(hash)).map(|(name, _)| name.to_owned()),
            _ => None,
        })
        .or_else(|| {
            parts.windows(4).find_map(|four| match four {
                ["build", package, hash, "fingerprint"] if is_hash(hash) => Some((*package).to_owned()),
                _ => None,
            })
        })
}

/// A build script run's `rerun-if-changed` paths, from its fingerprint's JSON:
/// `"local":[{"RerunIfChanged":{"output":…,"paths":["build.rs"]}}]`.
fn rerun_if_changed(text: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else { return Vec::new() };
    let locals = value.get("local").and_then(serde_json::Value::as_array).into_iter().flatten();
    locals
        .filter_map(|local| local.get("RerunIfChanged")?.get("paths")?.as_array())
        .flatten()
        .filter_map(|path| path.as_str().map(ToOwned::to_owned))
        .collect()
}

/// The paths that differ from the entry: those whose `-s` line is on one side only (a mode or
/// content change, or a file on one side only), plus the worktree's edited paths, deduplicated
/// and sorted, as the script's `comm` and `sort -u` had them.
fn changed_paths(entry: &[String], now: &[String], edited: &[String]) -> Vec<String> {
    let entry: HashSet<&str> = entry.iter().map(String::as_str).filter(|line| !line.is_empty()).collect();
    let now: HashSet<&str> = now.iter().map(String::as_str).filter(|line| !line.is_empty()).collect();
    let mut changed = BTreeSet::new();
    for line in entry.symmetric_difference(&now) {
        let path = path_of(line);
        if !path.is_empty() {
            changed.insert(path.to_owned());
        }
    }
    for path in edited.iter().filter(|path| !path.is_empty()) {
        changed.insert(path.clone());
    }
    changed.into_iter().collect()
}

/// `(^|/)Cargo\.(toml|lock)$`, `^\.cargo/` or `^rust-toolchain\.toml$`, as the script's grep had
/// them: a nested manifest counts, a `rust-toolchain.toml` below the root does not.
fn manifest_change(path: &str) -> bool {
    path == "Cargo.toml"
        || path == "Cargo.lock"
        || path.ends_with("/Cargo.toml")
        || path.ends_with("/Cargo.lock")
        || path.starts_with(".cargo/")
        || path == "rust-toolchain.toml"
}

fn set_modified(path: &Path, when: SystemTime) -> Result<(), String> {
    let file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    file.set_times(FileTimes::new().set_modified(when)).map_err(|e| format!("{}: {e}", path.display()))
}

/// Extracts `ws.tar` into the target dir by the main restore's rules, the target dir being the one
/// place it may fill: staged beside it, no name or link that leads out of it or into git's
/// directories (also through a symlink), moved in place only once the last entry is checked.
fn extract(cwd: &Path, tar_path: &Path, target: &Path) -> Result<(), String> {
    // `./` keeps a target dir named `~…` from being read as the home, which is then never used.
    let line = if target.is_absolute() { target.to_owned() } else { Path::new(".").join(target) };
    let line = line.to_str().ok_or_else(|| format!("{}: not UTF-8", target.display()))?;
    let places = Places::parse(&[line], cwd, cwd)?;
    let clear_of_git = || places.avoid(&gitdir::dirs(cwd), gitdir::real);
    clear_of_git()?;
    let file = File::open(tar_path).map_err(|e| format!("{}: {e}", tar_path.display()))?;
    let unpacking = |e| format!("unpacking {}: {e}", tar_path.display());
    let stage = Stage::untar(BufReader::new(file), &places, "workspace", target).map_err(unpacking)?;
    clear_of_git()?;
    stage.commit().map_err(unpacking)
}

/// `trim`: the members' artifacts go, and with them everything in the target that is not a profile
/// (or leads to or is in one), so only the dependencies stay. Cargo is understood first: a broken
/// cargo deletes nothing.
pub(crate) fn trim() -> u8 {
    let target = target_dir();
    match fs::symlink_metadata(&target) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return 0,
        Err(e) => return fail(format!("{}: {e}", target.display())),
        Ok(meta) if !(meta.is_dir() || meta.file_type().is_symlink() && fs::metadata(&target).is_ok_and(|m| m.is_dir())) => {
            return fail(format!("{}: not a directory", target.display()));
        }
        Ok(_) => {}
    }
    let names = match member_names() {
        Ok(names) => names,
        Err(e) => return fail(e),
    };
    let units = member_units(&target, &names);
    for rel in &units {
        let path = target.join(rel);
        if fs::symlink_metadata(&path).is_ok()
            && let Err(e) = remove_path(&path)
        {
            return fail(e);
        }
    }
    // The profiles are found again, as the script found them after the deletion: a profile the
    // members were all of is gone with them.
    let keep = profiles(&target);
    let mut found = Vec::new();
    collect_depth(&target, 1, &mut found);
    for path in found {
        let Some(name) = path.file_name() else { continue };
        if name == "CACHEDIR.TAG" || name == ".rustc_info.json" {
            continue;
        }
        let Ok(rel) = path.strip_prefix(&target) else { continue };
        if fs::symlink_metadata(&path).is_err() || keep_entry(rel, &keep) {
            continue;
        }
        if let Err(e) = remove_path(&path) {
            return fail(e);
        }
    }
    for profile in &keep {
        let abs = target.join(profile);
        if !is_real_dir(&abs) {
            continue;
        }
        let old_style = is_old_profile(&abs);
        for child in entries(&abs) {
            let keep_child =
                child.file_name().is_some_and(|name| name == "build" || (old_style && (name == ".fingerprint" || name == "deps")));
            if keep_child {
                continue;
            }
            if let Err(e) = remove_path(&child) {
                return fail(e);
            }
        }
        let build = abs.join("build");
        if is_real_dir(&build) {
            for package in entries(&build) {
                let empty = is_real_dir(&package) && fs::read_dir(&package).is_ok_and(|mut read| read.next().is_none());
                if empty && let Err(e) = remove_path(&package) {
                    return fail(e);
                }
            }
        }
    }
    say::log(&format!("workspace-cache: trimmed {} to {} bytes of dependencies", target.display(), size_of(&target)));
    0
}

/// The target's entries at relative depth 1 and 2, never descending a symlinked dir (the
/// symlinked entry itself is listed, and unlinked, never followed).
fn collect_depth(target: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    if depth > 2 {
        return;
    }
    for child in entries(target) {
        out.push(child.clone());
        if depth < 2 && is_real_dir(&child) {
            collect_depth(&child, depth + 1, out);
        }
    }
}

/// Whether an entry at depth 1 or 2 stays: it is a profile, an ancestor of a profile, or inside
/// one (its parent is a profile).
fn keep_entry(rel: &Path, profiles: &[PathBuf]) -> bool {
    profiles.iter().any(|profile| {
        profile == rel
            || profile.strip_prefix(rel).is_ok_and(|rest| !rest.as_os_str().is_empty())
            || rel.parent() == Some(profile.as_path())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_changed_set_is_the_symmetric_difference_plus_edited() {
        let line = |sha: &str, path: &str| format!("100644 blob {sha}\t{path}").to_string();
        let entry = vec![line("111", "src/a.rs"), line("222", "src/b.rs"), line("333", "src/gone.rs")];
        let now = vec![line("111", "src/a.rs"), line("999", "src/b.rs"), line("444", "src/d.rs")];
        // b changed its blob, d is new, gone is only in the entry, c was edited in the worktree.
        assert_eq!(
            changed_paths(&entry, &now, &["src/c.rs".to_owned(), "src/b.rs".to_owned()]),
            ["src/b.rs", "src/c.rs", "src/d.rs", "src/gone.rs"]
        );
        assert_eq!(changed_paths(&entry, &entry, &[]), Vec::<String>::new());
        assert_eq!(changed_paths(&[], &[], &[String::new()]), Vec::<String>::new());
    }

    #[test]
    fn workspace_manifest_change_matcher() {
        for path in ["Cargo.toml", "crates/x/Cargo.toml", "Cargo.lock", "foo/Cargo.lock", ".cargo/config.toml", "rust-toolchain.toml"] {
            assert!(manifest_change(path), "{path}");
        }
        for path in [
            "src/Cargo.toml.bak",
            "src/Cargo.lock2",
            "sub/rust-toolchain.toml",
            "src/a.rs",
            "fooCargo.toml",
            ".cargo",
            "x/.cargo/config.toml",
        ] {
            assert!(!manifest_change(path), "{path}");
        }
    }

    #[test]
    fn workspace_profiles_detected_on_a_fabricated_tree() {
        let root = tempdir("profiles");
        let target = root.join("target");
        let fingerprint = |profile: &Path, hash: &str| fs::create_dir_all(profile.join("build/demo").join(hash).join("fingerprint"));
        fingerprint(&target.join("ci"), "0123456789abcdef").expect("mkdir");
        fingerprint(&target.join("x86_64-pc-windows-msvc/ci"), "fedcba9876543210").expect("mkdir");
        // A fingerprint that is a file, and a hash that is not 16 lowercase hex, make no profile.
        let plain = target.join("plain/build/demo/0123456789abcdef");
        fs::create_dir_all(&plain).expect("mkdir");
        fs::write(plain.join("fingerprint"), "x").expect("write");
        fingerprint(&target.join("bad"), "0123456789abcde").expect("mkdir");
        fingerprint(&target.join("bad2"), "0123456789ABCDEF").expect("mkdir");
        // Cargo up to 1.99's layout: a .fingerprint directory names the profile.
        fs::create_dir_all(target.join("old/.fingerprint/demo-0123456789abcdef")).expect("mkdir");
        fs::create_dir_all(target.join("aarch64-apple-darwin/old/.fingerprint/demo-0123456789abcdef")).expect("mkdir");
        // A symlinked dir is never descended into.
        std::os::unix::fs::symlink(target.join("ci"), target.join("linked")).expect("symlink");
        assert_eq!(
            profiles(&target),
            [
                PathBuf::from("aarch64-apple-darwin/old"),
                PathBuf::from("ci"),
                PathBuf::from("old"),
                PathBuf::from("x86_64-pc-windows-msvc/ci")
            ]
        );
        fs::remove_dir_all(&root).expect("clean up");
    }

    #[test]
    fn workspace_old_layout_names_match_exactly() {
        let names = Members {
            packages: ["demo-core".to_owned(), "demo".to_owned()].into_iter().collect(),
            old: ["demo-core", "demo_core", "demo", "e2e"].into_iter().map(str::to_owned).collect(),
        };
        let h = "0123456789abcdef";
        for name in [format!("demo-core-{h}"), format!("demo-{h}"), format!("e2e-{h}")] {
            assert!(old_entry(&name, &names, false), "{name}");
        }
        for name in [
            format!("libdemo_core-{h}.rlib"),
            format!("libdemo_core-{h}.rmeta"),
            format!("demo_core-{h}.d"),
            format!("demo-{h}"),
            format!("e2e-{h}"),
        ] {
            assert!(old_entry(&name, &names, true), "{name}");
        }
        for name in [
            format!("demo-corex-{h}"),
            format!("libdemo_core-{h}.tar.gz"),
            format!("libdemo_core-{h}.RLIB"),
            h.to_string(),
            format!("demo-{}", "0123456789ABCDEF"),
        ] {
            assert!(!old_entry(&name, &names, true), "{name}");
        }
        // `.fingerprint`/`build` entries take no `lib` prefix and no extension.
        for name in [format!("libdemo_core-{h}"), format!("demo-{h}.d")] {
            assert!(!old_entry(&name, &names, false), "{name}");
        }
    }

    #[test]
    fn workspace_dep_info_is_rustcs_own_only() {
        let own = Path::new("ci/build/app/0123456789abcdef/out/app.d");
        let text = "/w/target/ci/build/app/0123456789abcdef/out/app.d: src/main.rs src/a\\ b.rs /w/target/gen.rs\n\
                    /w/target/ci/build/app/0123456789abcdef/out/app: src/main.rs\n\nsrc/main.rs:\n\n# env-dep:OUT_DIR=/w\n";
        assert_eq!(dep_info_sources(text, own), ["src/main.rs", "src/a b.rs", "/w/target/gen.rs", "src/main.rs"]);
        // A C compiler's `.d` in `OUT_DIR` names an object file first: what it lists is not cargo's to watch.
        assert_eq!(dep_info_sources("foo.o: foo.c data.txt\n", own), Vec::<String>::new());
        assert_eq!(dep_info_sources("/w/target/other.d: data.txt\n", own), Vec::<String>::new());
        assert_eq!(dep_info_sources("", own), Vec::<String>::new());
    }

    #[test]
    fn workspace_build_script_inputs_by_package() {
        let h = "0123456789abcdef";
        for (path, package) in [
            (format!("debug/build/my-app/{h}/fingerprint/run-build-script-build-script-build.json"), Some("my-app")),
            (format!("x86_64-unknown-linux-gnu/ci/.fingerprint/my-app-{h}/run-build-script-build-script-build.json"), Some("my-app")),
            (format!("debug/build/my-app/{h}/out/x.json"), None),
            ("debug/.fingerprint/my-app-0123/x.json".to_owned(), None),
        ] {
            assert_eq!(fingerprint_package(Path::new(&path)).as_deref(), package, "{path}");
        }
        let json = r#"{"local":[{"RerunIfChanged":{"output":"o","paths":["build.rs","data"]}},{"RerunIfEnvChanged":{"var":"X"}}]}"#;
        assert_eq!(rerun_if_changed(json), ["build.rs", "data"]);
        assert_eq!(rerun_if_changed(r#"{"local":[{"CheckDepInfo":{"dep_info":"d"}}]}"#), Vec::<String>::new());
        assert_eq!(rerun_if_changed("not json"), Vec::<String>::new());
        let inputs = [PathBuf::from("/w/src/main.rs"), PathBuf::from("/w/data")];
        for (path, known) in [("/w/src/main.rs", true), ("/w/data/x/y", true), ("/w/data.txt", false), ("/w/src", false)] {
            assert_eq!(traced(Path::new(path), &inputs), known, "{path}");
        }
    }

    fn tempdir(name: &str) -> PathBuf {
        // `CARGO_TARGET_TMPDIR`, found from target/debug/deps/<test>: cargo names it only to integration tests.
        let exe = std::env::current_exe().expect("the test's path");
        let dir = exe.ancestors().nth(3).expect("target").join(format!("tmp/workspace-{name}-{}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }
}
