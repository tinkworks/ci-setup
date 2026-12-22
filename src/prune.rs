//! Deletes what the build no longer uses from a profile's directory in `target`, so that an entry saved after a
//! `partial` hit doesn't keep every crate built for an older profile, feature or `Cargo.lock`.
//!
//! What is used comes from cargo itself: the `--message-format=json` of the job's own commands names every file of
//! every unit with the 16 hex digits cargo puts in its name. Only a name that has that shape and a hash that no
//! message mentions is deleted. Anything else stays: if cargo changes its names, the entry gets bigger or the next build
//! compiles more, and no build is ever wrong.
//!
//! Two layouts of a profile's directory are known, and a directory may hold both (an entry saved by one cargo and used by
//! the next): up to cargo 1.99 a unit's files are `deps/<name>-<hash>*`, `.fingerprint/<name>-<hash>/` and, for a build
//! script, `build/<name>-<hash>/`; from 1.100 all of a unit's files are in `build/<package>/<hash>/{fingerprint,out,run}`,
//! with the hash alone as the name. Which one an entry is in is read from the entry, not from cargo's version.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::failure::{Failure, Kind};

/// The directories of a profile that hold units, named by a hash. Nothing else in `target` is looked at.
const UNITS: [&str; 3] = ["deps", "build", ".fingerprint"];

/// The hash in a name such as `libfoo-0123456789abcdef.rlib`, `foo-0123456789abcdef` or `foo-0123456789abcdef.d`.
fn hash_of(name: &str) -> Option<&str> {
    let stem = name.split('.').next()?;
    let (crate_name, hash) = stem.rsplit_once('-')?;
    (is_hash(hash) && !crate_name.is_empty()).then_some(hash)
}

/// Whether a name is 16 lowercase hex digits and nothing else: the directory of a unit in the layout of cargo 1.100.
fn is_hash(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A unit that cargo reported by a path with no hash in it, such as `target/debug/ci-setup`, an example uplifted to
/// `target/debug/examples/foo`, a local cdylib or a `cargo doc` page.
#[derive(Debug)]
struct Loose {
    paths: Vec<PathBuf>,
    /// The package's name, with `-` as `_`. `None` is a message that doesn't say: then it may be any package.
    package: Option<String>,
    mark: Mark,
}

/// What the `.json` file in a unit's fingerprint directory is called: `<kind>-<target>`, with `-` as `_`.
#[derive(Debug, PartialEq)]
enum Mark {
    /// Such as `bin_ci_setup`, `example_foo` or `lib_foo`.
    Is(String),
    /// A `cargo doc` unit: `doc-lib-foo`, `doc-bin-foo`.
    Doc,
    /// A kind of unit this doesn't know: every unit of the package may be it.
    Unknown,
}

impl Mark {
    fn of(message: &Value, paths: &[PathBuf]) -> Self {
        if paths.iter().all(|path| is_doc_page(path)) {
            return Self::Doc;
        }
        let target = message.get("target");
        let name = target.and_then(|t| t.get("name")).and_then(Value::as_str);
        let kind = target.and_then(|t| t.get("kind")).and_then(|k| k.get(0)).and_then(Value::as_str);
        let test = message.get("profile").and_then(|p| p.get("test")).and_then(Value::as_bool);
        let kind = match kind {
            Some(kind @ ("bin" | "example")) => kind,
            Some("lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro") => "lib",
            _ => return Self::Unknown,
        };
        match name {
            Some(name) if test == Some(false) => Self::Is(format!("{kind}_{}", name.replace('-', "_"))),
            _ => Self::Unknown,
        }
    }

    /// Whether a fingerprint directory may be this unit's. Only one whose `.json` files all name something else is not:
    /// one that can't be read, or has none, may be.
    fn may_be(&self, fingerprint: &Path) -> bool {
        let Ok(entries) = fs::read_dir(fingerprint) else { return true };
        let mut others = false;
        for entry in entries {
            let Ok(entry) = entry else { return true };
            let name = entry.file_name();
            let Some(name) = name.to_str().and_then(|n| n.strip_suffix(".json")) else { continue };
            let same = match self {
                // `doc-`: rustdoc's JSON is no page, and its message looks like the library's.
                Self::Is(mark) => name.strip_prefix("doc-").unwrap_or(name).replace('-', "_") == *mark,
                Self::Doc => name.starts_with("doc-"),
                Self::Unknown => true,
            };
            if same {
                return true;
            }
            others = true;
        }
        !others
    }
}

/// What cargo's messages say the build uses.
#[derive(Default, Debug)]
pub(crate) struct Used {
    hashes: HashSet<String>,
    loose: Vec<Loose>,
}

/// A page of a `cargo doc` unit: cargo names `target/doc/<crate>/index.html`. A directory named `doc` somewhere above a
/// local cdylib's `.so` is no sign, so the file has to be a page too.
fn is_doc_page(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "html") && path.components().any(|c| c.as_os_str() == "doc")
}

/// The package's name in a `package_id`, either `name 0.1.0 (source)` or `source#name@0.1.0` or `source#0.1.0`.
fn package_name(id: &str) -> Option<&str> {
    if let Some((source, rest)) = id.split_once('#') {
        let name = rest.split('@').next().filter(|n| n.chars().next().is_some_and(|c| !c.is_ascii_digit()));
        // A git source may end in `?branch=...`.
        let source = source.split('?').next().unwrap_or(source);
        return name.or_else(|| source.trim_end_matches('/').rsplit('/').next());
    }
    id.split(' ').next()
}

/// Whether cargo's path of a unit's file names the unit: `<name>-<hash>*`, `build/<name>-<hash>/<file>` or
/// `build/<package>/<hash>/out/<file>`. A hash further up is the name of a directory that `target` happens to be in.
fn names_its_unit(components: &[&str]) -> bool {
    match components {
        [.., file] if hash_of(file).is_some() => true,
        [.., "build", unit, _] if hash_of(unit).is_some() => true,
        [.., "build", _, unit, "out", _] => is_hash(unit),
        _ => false,
    }
}

/// Whether a file that cargo reported is of the profile beside this one, as `target/release/foo` is for `target/debug`. A
/// path elsewhere is no such sign: with `build.build-dir` cargo puts the program and its unit in different trees.
fn of_a_sibling(path: &Path, profile: &Path) -> bool {
    let mut dir = path.parent();
    if dir.is_some_and(|d| d.ends_with("examples")) {
        dir = dir.and_then(Path::parent);
    }
    let (Some(theirs), Some(ours)) = (dir.and_then(Path::file_name), profile.file_name()) else { return false };
    let theirs_dir = profile.with_file_name(theirs);
    theirs != ours && UNITS.iter().any(|name| theirs_dir.join(name).is_dir())
}

impl Used {
    pub(crate) fn extend(&mut self, other: Self) {
        self.hashes.extend(other.hashes);
        self.loose.extend(other.loose);
    }

    /// The hashes of the units that cargo reported without one: more than needed, never less, as long as the messages are
    /// those of the last commands that wrote these files.
    ///
    /// Cargo hard links such a file to the one in `deps`, `examples` or a unit's `out`, whose hash it is. It copies it
    /// instead on macOS and where linking fails, and a file reported twice (two commands with other features, say) links
    /// only to the unit that was put there last. So a link counts only for a file that one message names. Any other unit
    /// keeps every hash whose fingerprint may be its own, by the package's name and the kind and name of the
    /// target, but for a build made from a crate that nothing uses any more.
    fn resolve(&self, profile: &Path, split: &[(PathBuf, PathBuf)]) -> HashSet<String> {
        let mut found = HashSet::new();
        if self.loose.is_empty() {
            return found;
        }
        // The file's identity, and the hash of the unit it belongs to.
        let mut files: Vec<((u64, u64), String)> = Vec::new();
        let mut add = |entry: &fs::DirEntry, hash: Option<&str>| {
            let name = entry.file_name();
            let hash = hash.or_else(|| name.to_str().and_then(hash_of)).map(str::to_owned);
            if let (Some(hash), Ok(meta)) = (hash, entry.metadata()) {
                files.push(((meta.dev(), meta.ino()), hash));
            }
        };
        for dir in ["deps", "examples"] {
            fs::read_dir(profile.join(dir)).into_iter().flatten().flatten().for_each(|entry| add(&entry, None));
        }
        // A package's name, a unit's hash and its fingerprint directory, in either layout.
        let mut units: Vec<(String, String, PathBuf)> = Vec::new();
        for (package, unit) in split {
            let hash = unit.file_name().and_then(|n| n.to_str());
            fs::read_dir(unit.join("out")).into_iter().flatten().flatten().for_each(|entry| add(&entry, hash));
            if let (Some(package), Some(hash)) = (package.file_name().and_then(|n| n.to_str()), hash) {
                units.push((package.replace('-', "_"), hash.to_owned(), unit.join("fingerprint")));
            }
        }
        for entry in fs::read_dir(profile.join(".fingerprint")).into_iter().flatten().flatten() {
            let name = entry.file_name();
            if let Some((package, hash)) = name.to_str().filter(|n| hash_of(n).is_some()).and_then(|n| n.rsplit_once('-')) {
                units.push((package.replace('-', "_"), hash.to_owned(), entry.path()));
            }
        }
        let ids: Vec<HashSet<(u64, u64)>> = self
            .loose
            .iter()
            .map(|unit| unit.paths.iter().filter_map(|path| fs::metadata(path).ok()).map(|m| (m.dev(), m.ino())).collect())
            .collect();
        let mut named: HashMap<(u64, u64), usize> = HashMap::new();
        for id in ids.iter().flatten() {
            *named.entry(*id).or_default() += 1;
        }
        let mut maybe: HashSet<&str> = HashSet::new();
        for (unit, ids) in self.loose.iter().zip(&ids) {
            let linked: Vec<&String> = files.iter().filter(|(id, _)| ids.contains(id)).map(|(_, hash)| hash).collect();
            if !linked.is_empty() && ids.iter().all(|id| named.get(id) == Some(&1)) {
                found.extend(linked.into_iter().cloned());
                continue;
            }
            if unit.mark != Mark::Doc && unit.paths.iter().all(|path| of_a_sibling(path, profile)) {
                continue;
            }
            let mine = units.iter().filter(|(package, _, fingerprint)| {
                unit.package.as_ref().is_none_or(|name| name == package) && unit.mark.may_be(fingerprint)
            });
            maybe.extend(mine.map(|(_, hash, _)| hash.as_str()));
        }
        // An old build of the target was built from a crate that is here and that nothing uses any more. A crate that isn't
        // here says nothing: with `--target` the build scripts and proc macros are in another profile's directory.
        let prints: Vec<(&str, Prints)> = units.iter().map(|(_, hash, dir)| (hash.as_str(), Prints::read(dir))).collect();
        loop {
            let (mut live, mut old) = (HashSet::new(), HashSet::new());
            for (hash, prints) in &prints {
                let used = self.hashes.contains(*hash) || found.contains(*hash) || maybe.contains(hash);
                if used { &mut live } else { &mut old }.extend(prints.own.iter().copied());
            }
            let before = maybe.len();
            for (hash, prints) in &prints {
                if prints.deps.iter().any(|dep| old.contains(dep) && !live.contains(dep)) {
                    maybe.remove(hash);
                }
            }
            if maybe.len() == before {
                break;
            }
        }
        found.extend(maybe.into_iter().map(str::to_owned));
        found
    }
}

/// What a unit's fingerprint directory says of it: its own fingerprint, and those of the units it was built from. What
/// can't be read is left out.
#[derive(Default)]
struct Prints {
    own: Vec<u64>,
    deps: Vec<u64>,
}

impl Prints {
    fn read(dir: &Path) -> Self {
        let mut prints = Self::default();
        for path in fs::read_dir(dir).into_iter().flatten().flatten().map(|entry| entry.path()) {
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            // `lib-foo` has the fingerprint in hex, its lowest byte first, and `lib-foo.json` what it is made of.
            let own = fs::read_to_string(path.with_extension("")).ok();
            prints.own.extend(own.and_then(|hex| u64::from_str_radix(hex.trim(), 16).ok()).map(u64::swap_bytes));
            let json = fs::read(&path).ok().and_then(|text| serde_json::from_slice::<Value>(&text).ok());
            let deps = json.as_ref().and_then(|j| j.get("deps")).and_then(Value::as_array);
            prints.deps.extend(deps.into_iter().flatten().filter_map(|dep| dep.get(3).and_then(Value::as_u64)));
        }
        prints
    }
}

/// The units of the layout of cargo 1.100 under a profile's `build`: `build/<package>/<hash>`, each a real directory, with
/// the package's directory. A symlink is neither.
fn split_units(build: &Path) -> Vec<(PathBuf, PathBuf)> {
    let real_dir = |entry: &fs::DirEntry| entry.file_type().is_ok_and(|t| t.is_dir());
    // `build` itself, too: a symlink there may lead out of `target`.
    if !fs::symlink_metadata(build).is_ok_and(|m| m.is_dir()) {
        return Vec::new();
    }
    let packages = fs::read_dir(build).into_iter().flatten().flatten().filter(real_dir);
    let mut units = Vec::new();
    for package in packages {
        let children = fs::read_dir(package.path()).into_iter().flatten().flatten();
        for unit in children.filter(real_dir).filter(|unit| unit.file_name().to_str().is_some_and(is_hash)) {
            units.push((package.path(), unit.path()));
        }
    }
    units
}

/// The hashes one cargo command's messages use. Anything that isn't a message is skipped, as cargo's own output can be
/// mixed in. Errors when the stream has no `build-finished`, or one that isn't `success: true`, as a failed or cut-short
/// command doesn't name every unit; and when no unit is named, as then the command did not run, or cargo's messages are not
/// what this knows.
pub(crate) fn used(source: &str, reader: impl BufRead) -> Result<Used, Failure> {
    let mut used = Used::default();
    let mut units = 0_usize;
    let (mut finished, mut failed) = (false, false);
    for line in reader.split(b'\n') {
        let line = line.map_err(|e| Failure::new(Kind::Prune, format!("{source}: {e}")))?;
        let Ok(message) = serde_json::from_slice::<Value>(&line) else { continue };
        let (paths, built): (Vec<&str>, bool) = match message.get("reason").and_then(Value::as_str) {
            Some("compiler-artifact") => {
                let files = message.get("filenames").and_then(Value::as_array).into_iter().flatten();
                (files.chain(message.get("executable")).filter_map(Value::as_str).collect(), true)
            }
            Some("build-script-executed") => (message.get("out_dir").and_then(Value::as_str).into_iter().collect(), false),
            Some("build-finished") => {
                finished = true;
                failed |= message.get("success").and_then(Value::as_bool) != Some(true);
                continue;
            }
            _ => continue,
        };
        units += 1;
        let (mut loose, mut hashed) = (Vec::new(), false);
        for path in paths {
            let components: Vec<&str> = path.split(['/', '\\']).collect();
            for (at, component) in components.iter().enumerate() {
                // `build/<package>/<hash>/...` is a unit of cargo 1.100; a bare hash elsewhere is no unit's.
                let bare = (at >= 2 && components[at - 2] == "build" && is_hash(component)).then_some(*component);
                used.hashes.extend(hash_of(component).or(bare).map(str::to_owned));
            }
            hashed |= names_its_unit(&components);
            if built && path.rsplit(['/', '\\']).next().and_then(hash_of).is_none() {
                loose.push(PathBuf::from(path));
            }
        }
        // A unit with a hash in any file name is found by it; the rest by a link, or else by its fingerprint.
        if !loose.is_empty() && !hashed {
            let package = message.get("package_id").and_then(Value::as_str).and_then(package_name).map(|n| n.replace('-', "_"));
            let mark = Mark::of(&message, &loose);
            used.loose.push(Loose { paths: loose, package, mark });
        }
    }
    if failed {
        return Err(Failure::new(Kind::Prune, format!("{source}: a build failed: nothing was deleted")));
    }
    if !finished {
        return Err(Failure::new(Kind::Prune, format!("{source}: no build-finished message: cut short? nothing was deleted")));
    }
    if used.hashes.is_empty() && used.loose.iter().all(|unit| unit.package.is_none()) {
        let seen = if units == 0 { "no compiler-artifact or build-script-executed message" } else { "no file named by a hash" };
        return Err(Failure::new(Kind::Prune, format!("{source}: {seen}: nothing was deleted")));
    }
    Ok(used)
}

/// What a profile's directory holds that no message uses.
pub(crate) struct Stale {
    paths: Vec<PathBuf>,
    kept: usize,
}

/// Finds the entries to delete, and deletes none. Errors when the directory is no profile's, or when none of its
/// entries is one the messages name: then the names are not what they were, and deleting all would be a guess.
pub(crate) fn find(profile: &Path, used: &Used) -> Result<Stale, Failure> {
    let usage = |what: String| Failure::new(Kind::Usage, format!("{}: {what}", profile.display()));
    let disk = |dir: &Path, e: io::Error| Failure::new(Kind::Disk, format!("{}: {e}", dir.display()));
    // A symlink is never followed: it may lead out of `target`, to what isn't ours to delete from.
    let real_dir = |dir: &Path| fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir());
    if fs::symlink_metadata(profile).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(usage("a symlink: not followed".to_owned()));
    }
    let dirs: Vec<PathBuf> = UNITS.iter().map(|name| profile.join(name)).filter(|dir| real_dir(dir)).collect();
    if dirs.is_empty() {
        return Err(usage(format!("none of {} is in it: not a cargo profile's directory", UNITS.join(", "))));
    }
    let split = split_units(&profile.join("build"));
    let resolved = used.resolve(profile, &split);
    let in_use = |hash: &str| used.hashes.contains(hash) || resolved.contains(hash);
    let (mut paths, mut kept, mut matched) = (Vec::new(), 0, 0);
    for dir in dirs {
        for entry in fs::read_dir(&dir).map_err(|e| disk(&dir, e))? {
            let entry = entry.map_err(|e| disk(&dir, e))?;
            // A package's directory of cargo 1.100's layout is judged unit by unit, below.
            if split.iter().any(|(package, _)| *package == entry.path()) {
                continue;
            }
            // A name that isn't text, or has no hash, is not ours to judge.
            let name = entry.file_name();
            match name.to_str().and_then(hash_of) {
                Some(hash) if in_use(hash) => matched += 1,
                Some(_) => {
                    paths.push(entry.path());
                    continue;
                }
                None => {}
            }
            kept += 1;
        }
    }
    let mut packages: Vec<&PathBuf> = split.iter().map(|(package, _)| package).collect();
    packages.dedup();
    for package in packages {
        let (mut stale, mut all) = (Vec::new(), 0);
        for (_, unit) in split.iter().filter(|(p, _)| p == package) {
            all += 1;
            let hash = unit.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if in_use(hash) {
                matched += 1;
            } else {
                stale.push(unit.clone());
            }
        }
        kept += all - stale.len();
        // Nothing else in it: the package's directory goes with its units.
        let others = fs::read_dir(package).map_err(|e| disk(package, e))?.count();
        if stale.len() == all && others == all {
            paths.push(package.clone());
        } else {
            paths.extend(stale);
        }
    }
    if matched == 0 {
        let what = "no entry has a hash that cargo's messages name: the wrong directory, or names that changed";
        return Err(Failure::new(Kind::Prune, format!("{}: {what}: nothing was deleted", profile.display())));
    }
    Ok(Stale { paths, kept })
}

impl Stale {
    /// Deletes them, and says how many and how many bytes.
    pub(crate) fn delete(self) -> Result<(usize, u64), Failure> {
        let mut bytes = 0;
        for path in &self.paths {
            bytes += size(path);
            let removed = match fs::symlink_metadata(path) {
                Ok(m) if m.is_dir() => fs::remove_dir_all(path),
                _ => fs::remove_file(path),
            };
            removed.map_err(|e| Failure::new(Kind::Disk, format!("{}: {e}", path.display())))?;
        }
        Ok((self.paths.len(), bytes))
    }

    pub(crate) fn kept(&self) -> usize {
        self.kept
    }
}

/// Bytes in a file or a tree, without following symlinks.
fn size(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else { return 0 };
    if !meta.is_dir() {
        return meta.len();
    }
    let entries = fs::read_dir(path).into_iter().flatten().flatten();
    entries.map(|entry| size(&entry.path())).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "0123456789abcdef";
    const B: &str = "fedcba9876543210";

    #[test]
    fn reads_the_hash_in_a_name() {
        for (name, hash) in [
            ("libfoo-0123456789abcdef.rlib", Some(A)),
            ("foo-0123456789abcdef", Some(A)),
            ("foo_bar-0123456789abcdef.d", Some(A)),
            ("libfoo-0123456789abcdef.so", Some(A)),
            ("foo-0123456789abcdef.dSYM", Some(A)),
            ("a-b-0123456789abcdef", Some(A)),
            ("foo-0123456789ABCDEF", None),
            ("foo-0123456789abcde", None),
            ("foo-0123456789abcdef0", None),
            ("foo-0123456789abcdeg", None),
            ("-0123456789abcdef", None),
            (".fingerprint", None),
            ("0123456789abcdef", None),
            (".lock", None),
            ("output", None),
        ] {
            assert_eq!(hash_of(name), hash, "{name}");
        }
    }

    fn messages(text: &str) -> Result<Used, Failure> {
        used("test", text.as_bytes())
    }

    #[test]
    fn collects_hashes_from_artifacts_and_build_scripts() {
        let text = format!(
            "Compiling foo\n\
             {{\"reason\":\"compiler-artifact\",\"filenames\":[\"/t/debug/deps/libfoo-{A}.rlib\",\"/t/debug/deps/libfoo-{A}.rmeta\"],\"executable\":null}}\n\
             {{\"reason\":\"compiler-artifact\",\"filenames\":[\"/t/debug/deps/t-{B}\"],\"executable\":\"/t/debug/deps/t-{B}\"}}\n\
             {{\"reason\":\"build-script-executed\",\"out_dir\":\"/t/debug/build/bar-1111111111111111/out\"}}\n\
             {{\"reason\":\"compiler-message\",\"message\":{{}}}}\n\
             {{\"reason\":\"build-finished\",\"success\":true}}\n"
        );
        let used = messages(&text).expect("hashes");
        assert!(used.loose.is_empty());
        assert_eq!(used.hashes, HashSet::from([A.to_owned(), B.to_owned(), "1111111111111111".to_owned()]));
    }

    #[test]
    fn no_message_is_no_answer() {
        for text in [
            "",
            "not json\n",
            "{\"reason\":\"build-finished\",\"success\":true}\n",
            "{\"reason\":\"compiler-artifact\",\"filenames\":[\"/t/libfoo.rlib\"]}\n{\"reason\":\"build-finished\",\"success\":true}\n",
        ] {
            assert_eq!(messages(text).expect_err(text).kind, Kind::Prune, "{text}");
        }
    }

    #[test]
    fn a_failed_or_cut_short_stream_is_no_answer() {
        let artifact = format!("{{\"reason\":\"compiler-artifact\",\"filenames\":[\"/t/libfoo-{A}.rlib\"]}}\n");
        let failed = format!("{artifact}{{\"reason\":\"build-finished\",\"success\":false}}\n");
        for text in [failed, artifact.clone(), format!("{artifact}{{\"reason\":\"build-fini")] {
            assert_eq!(messages(&text).expect_err(&text).kind, Kind::Prune, "{text}");
        }
    }

    #[test]
    fn reads_a_package_name() {
        for (id, name) in [
            ("path+file:///w/ci-setup#0.2.0", Some("ci-setup")),
            ("path+file:///w/ci-setup#ci-setup@0.2.0", Some("ci-setup")),
            ("registry+https://github.com/rust-lang/crates.io-index#serde@1.0.0", Some("serde")),
            ("git+https://github.com/x/plug?branch=main#0.1.0", Some("plug")),
            ("serde 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)", Some("serde")),
        ] {
            assert_eq!(package_name(id), name, "{id}");
        }
    }

    /// A message as cargo prints it for a unit whose files have no hash in their names.
    fn unit(package: &str, kind: &str, target: &str, file: &str) -> String {
        format!(
            "{{\"reason\":\"compiler-artifact\",\"package_id\":\"path+file:///w/x#{package}@0.1.0\",\
             \"target\":{{\"kind\":[\"{kind}\"],\"name\":\"{target}\"}},\"profile\":{{\"test\":false}},\"filenames\":[\"{file}\"]}}\n"
        )
    }

    /// One command that built these units, and one crate whose files have the hash `KEEP`.
    fn command(units: &[String]) -> Used {
        let keep = format!("{{\"reason\":\"compiler-artifact\",\"filenames\":[\"/t/libkeep-{KEEP}.rlib\"]}}\n");
        messages(&format!("{}{keep}{{\"reason\":\"build-finished\",\"success\":true}}\n", units.concat())).expect("used")
    }

    const KEEP: &str = "aaaaaaaaaaaaaaaa";

    /// Hashes that say which unit they are in a test's failure.
    fn h(digit: u8) -> String {
        digit.to_string().repeat(16)
    }

    /// The files of cargo up to 1.99 for one unit: `kind-target` is its fingerprint's name.
    fn old_unit(profile: &Path, package: &str, mark: &str, file: &str, hash: &str) {
        let fingerprint = format!(".fingerprint/{package}-{hash}");
        touch(
            profile,
            &[
                format!("deps/{file}-{hash}"),
                format!("deps/{file}-{hash}.d"),
                format!("{fingerprint}/{mark}"),
                format!("{fingerprint}/{mark}.json"),
                format!("{fingerprint}/dep-{mark}"),
                format!("{fingerprint}/invoked.timestamp"),
            ],
        );
    }

    /// The hashes of what is deleted, each once.
    fn deleted_hashes(profile: &Path, used: &Used) -> Vec<String> {
        let paths = deleted(profile, used);
        let last = |path: &str| path.rsplit('/').next().map(str::to_owned).expect("name");
        let mut hashes: Vec<_> = paths.iter().map(|p| last(p)).map(|n| hash_of(&n).map_or(n.clone(), str::to_owned)).collect();
        hashes.sort();
        hashes.dedup();
        hashes
    }

    /// #100: cargo copies on macOS, and links elsewhere. With a copy nothing says which build of a target is the current
    /// one, so all of them stay with their files in `deps`; the same package's tests and other targets, and other
    /// packages' programs of the same name, still go.
    #[test]
    fn a_copied_program_keeps_its_file_in_deps() {
        for (kind, mark, target, reported) in [
            ("bin", "bin-my-lab", "my-lab", "my-lab"),
            ("example", "example-my-lab", "my-lab", "examples/my-lab"),
            ("cdylib", "lib-my_lab", "my_lab", "libmy_lab.dylib"),
            ("dylib", "lib-my_lab", "my_lab", "libmy_lab.dylib"),
            ("proc-macro", "lib-my_lab", "my_lab", "libmy_lab.dylib"),
            // Older cargos keep the `-` of a library's name.
            ("staticlib", "lib-my-lab", "my-lab", "libmy_lab.a"),
        ] {
            for dir in ["debug", "release", "x86_64-unknown-linux-gnu/debug"] {
                let root = tempdir("copied");
                let profile = root.join(dir);
                old_unit(&profile, "my-pkg", mark, "my_lab", &h(1));
                old_unit(&profile, "my-pkg", mark, "my_lab", &h(2));
                old_unit(&profile, "my-pkg", &format!("test-{mark}"), "my_lab", &h(3));
                old_unit(&profile, "my-pkg", "bin-other", "other", &h(4));
                old_unit(&profile, "your-pkg", mark, "my_lab", &h(5));
                touch(&profile, &[format!("deps/libkeep-{KEEP}.rlib")]);
                let file = profile.join(reported);
                fs::create_dir_all(file.parent().expect("parent")).expect("dir");
                fs::copy(profile.join(format!("deps/my_lab-{}", h(2))), &file).expect("copy");
                let used = command(&[unit("my-pkg", kind, target, &file.display().to_string())]);
                assert_eq!(deleted_hashes(&profile, &used), [h(3), h(4), h(5)], "{kind} in {dir}");
            }
        }
    }

    /// Two commands put two builds at one path, and the link is to the last: both stay. Once the path is named by one
    /// message, the link is the answer.
    #[test]
    fn a_link_does_not_speak_for_two_messages() {
        let root = tempdir("twice");
        let profile = root.join("debug");
        for hash in [h(1), h(2)] {
            old_unit(&profile, "my-lab", "bin-my-lab", "my_lab", &hash);
        }
        old_unit(&profile, "my-lab", "bin-other", "other", &h(4));
        touch(&profile, &[format!("deps/libkeep-{KEEP}.rlib")]);
        let file = profile.join("my-lab");
        fs::hard_link(profile.join(format!("deps/my_lab-{}", h(2))), &file).expect("link");
        let message = unit("my-lab", "bin", "my-lab", &file.display().to_string());
        let mut both = command(std::slice::from_ref(&message));
        assert_eq!(deleted_hashes(&profile, &both), [h(1), h(4)]);
        both.extend(command(&[message]));
        assert_eq!(deleted_hashes(&profile, &both), [h(4)]);
    }

    /// An old build of a program was built from a crate that nothing uses any more. One whose crates aren't here stays.
    #[test]
    fn a_build_from_an_old_crate_goes() {
        let root = tempdir("old-crate");
        let profile = root.join("debug");
        let print = |package: &str, mark: &str, hash: &str, own: &str, dep: u64| {
            old_unit(&profile, package, mark, package, hash);
            let file = profile.join(format!(".fingerprint/{package}-{hash}/{mark}"));
            fs::write(&file, own).expect("write");
            fs::write(file.with_extension("json"), format!("{{\"deps\":[[1,\"dep\",false,{dep}]]}}")).expect("write");
        };
        // The lowest byte is first: `0100000000000000` is 1.
        print("dep", "lib-dep", KEEP, "0100000000000000", 99);
        print("dep", "lib-dep", &h(9), "0200000000000000", 99);
        print("app", "bin-app", &h(1), "0300000000000000", 1);
        print("app", "bin-app", &h(2), "0400000000000000", 2);
        print("app", "bin-app", &h(3), "0500000000000000", 77);
        let used = command(&[unit("app", "bin", "app", "/w/target/debug/app")]);
        assert_eq!(deleted_hashes(&profile, &used), [h(2), h(9)]);
    }

    /// What can't be told apart stays: a fingerprint that is empty or unreadable, a kind of unit or a message this doesn't
    /// know.
    #[test]
    fn a_unit_that_may_be_the_one_stays() {
        let root = tempdir("unsure");
        let profile = root.join("debug");
        old_unit(&profile, "library", "test-lib-library", "library", &h(1));
        old_unit(&profile, "other", "lib-other", "other", &h(2));
        touch(&profile, &[format!("deps/library-{}", h(3)), format!(".fingerprint/library-{}/invoked.timestamp", h(3))]);
        touch(&profile, &[format!("deps/library-{}", h(4)), format!(".fingerprint/library-{}", h(4))]);
        touch(&profile, &[format!("deps/libkeep-{KEEP}.rlib")]);
        let known = unit("library", "bin", "library", "/w/target/debug/library");
        // A package whose name starts with `lib`, too.
        assert_eq!(deleted_hashes(&profile, &command(std::slice::from_ref(&known))), [h(1), h(2)]);
        for unknown in [known.replace("\"bin\"", "\"new-kind\""), known.replace(",\"profile\":{\"test\":false}", "")] {
            assert_eq!(deleted_hashes(&profile, &command(&[unknown])), [h(2)]);
        }
        let no_package = known.replace("package_id", "package");
        assert_eq!(deleted_hashes(&profile, &command(&[no_package])), [h(1), h(2)]);
    }

    /// A 16-digit name above `target`, as a cache or a sandbox may have, is not the unit's.
    #[test]
    fn a_hash_above_target_is_not_the_units() {
        for path in ["/build/job-1234567890abcdef/target/debug/lab", "/w/1234567890abcdef/out/debug/lab"] {
            assert_eq!(command(&[unit("lab", "bin", "lab", path)]).loose.len(), 1, "{path}");
        }
        for path in [
            "/t/debug/deps/liblab-1234567890abcdef.rmeta",
            "/t/debug/build/lab-1234567890abcdef/build-script-build",
            "/t/debug/build/lab/1234567890abcdef/out/build_script_build",
        ] {
            assert_eq!(command(&[unit("lab", "custom-build", "build-script-build", path)]).loose.len(), 0, "{path}");
        }
    }

    /// `target/release/lab` keeps nothing in `target/debug`. A program in a directory that has no units, as with cargo's
    /// `build.build-dir`, may be from any.
    #[test]
    fn a_program_of_the_profile_beside_it_keeps_nothing() {
        let root = tempdir("beside");
        let (debug, release) = (root.join("debug"), root.join("release"));
        for profile in [&debug, &release] {
            old_unit(profile, "lab", "bin-lab", "lab", &h(1));
            touch(profile, &[format!("deps/libkeep-{KEEP}.rlib")]);
        }
        touch(&root, &["doc/lab.json".to_owned(), "elsewhere/lab".to_owned()]);
        let used = |file: &str| command(&[unit("lab", "bin", "lab", &root.join(file).display().to_string())]);
        for file in ["release/lab", "release/examples/lab"] {
            assert_eq!(deleted_hashes(&debug, &used(file)), [h(1)], "{file}");
            assert_eq!(deleted_hashes(&release, &used(file)), [""; 0], "{file}");
        }
        for file in ["doc/lab.json", "elsewhere/lab", "elsewhere/debug/lab"] {
            assert_eq!(deleted_hashes(&debug, &used(file)), [""; 0], "{file}");
        }
    }

    /// A doc unit's page has no hash and no link: its `doc-*` fingerprints stay, and rustdoc's JSON, which is no page.
    #[test]
    fn a_doc_unit_keeps_its_doc_fingerprints() {
        let root = tempdir("docs");
        let profile = root.join("debug");
        old_unit(&profile, "my-docs", "doc-lib-my_docs", "x", &h(1));
        old_unit(&profile, "my-docs", "lib-my_docs", "my_docs", &h(2));
        old_unit(&profile, "my-docs", "test-lib-my_docs", "my_docs", &h(3));
        touch(&profile, &[format!("deps/libkeep-{KEEP}.rlib")]);
        let page = unit("my-docs", "lib", "my_docs", "/w/target/doc/my_docs/index.html");
        assert_eq!(deleted_hashes(&profile, &command(&[page])), [h(2), h(3)]);
        let json = unit("my-docs", "lib", "my_docs", "/w/target/doc/my_docs.json");
        assert_eq!(deleted_hashes(&profile, &command(&[json])), [h(3)]);
    }

    /// A cdylib built in a directory called `doc` is a library, not a page.
    #[test]
    fn a_directory_called_doc_does_not_make_a_doc_unit() {
        for (path, doc) in [
            ("/w/doc/app/target/debug/libplug.so", false),
            ("/w/doc/app/target/debug/plug.dll", false),
            ("/w/target/doc/plug/index.html", true),
            ("/w/target/x86_64-unknown-linux-gnu/doc/plug/index.html", true),
            ("/w/target/debug/plug/index.html", false),
        ] {
            assert_eq!(is_doc_page(Path::new(path)), doc, "{path}");
        }
        let unit = "{\"reason\":\"compiler-artifact\",\"package_id\":\"path+file:///w/p#plug@0.1.0\",\"target\":{\"name\":\"plug\"},\"filenames\":[\"/w/doc/app/target/debug/libplug.so\"]}\n";
        let text = format!(
            "{unit}{{\"reason\":\"compiler-artifact\",\"filenames\":[\"/t/libfoo-{A}.rlib\"]}}\n{{\"reason\":\"build-finished\",\"success\":true}}\n"
        );
        assert_ne!(messages(&text).expect("used").loose[0].mark, Mark::Doc);
    }

    /// Every command's `build-finished` counts, not the last one's.
    #[test]
    fn every_command_of_a_stream_must_have_succeeded() {
        let artifact = format!("{{\"reason\":\"compiler-artifact\",\"filenames\":[\"/t/libfoo-{A}.rlib\"]}}\n");
        let (ok, bad) = ("{\"reason\":\"build-finished\",\"success\":true}\n", "{\"reason\":\"build-finished\",\"success\":false}\n");
        assert!(messages(&format!("{artifact}{ok}{artifact}{ok}")).is_ok());
        for text in [
            format!("{artifact}{bad}{artifact}{ok}"),
            format!("{artifact}{ok}{artifact}{bad}"),
            format!("{artifact}{ok}{artifact}{bad}{ok}"),
        ] {
            assert_eq!(messages(&text).expect_err(&text).kind, Kind::Prune, "{text}");
        }
    }

    /// An example is uplifted to `examples/` as a hard link of the file in `deps`.
    #[test]
    fn an_example_keeps_the_file_it_links_to() {
        let root = tempdir("example");
        let profile = profile(&root);
        fs::create_dir_all(profile.join("examples")).expect("dir");
        fs::write(profile.join(format!("deps/ex-{B}")), "new").expect("write");
        fs::write(profile.join("deps/ex-3333333333333333"), "old").expect("write");
        fs::hard_link(profile.join(format!("deps/ex-{B}")), profile.join("examples/ex")).expect("link");
        let text = format!(
            "{{\"reason\":\"compiler-artifact\",\"package_id\":\"path+file:///w/p#0.1.0\",\"target\":{{\"name\":\"ex\"}},\"filenames\":[\"{0}/examples/ex\"],\"executable\":\"{0}/examples/ex\"}}\n\
             {{\"reason\":\"compiler-artifact\",\"filenames\":[\"/t/libfoo-{A}.rlib\"]}}\n\
             {{\"reason\":\"build-finished\",\"success\":true}}\n",
            profile.display()
        );
        let used = messages(&text).expect("used");
        assert_eq!(used.loose.len(), 1);
        let names: Vec<_> = find(&profile, &used)
            .expect("find")
            .paths
            .iter()
            .map(|p| p.file_name().expect("name").to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"ex-3333333333333333".to_owned()), "{names:?}");
        assert!(!names.contains(&format!("ex-{B}")), "{names:?}");
    }

    #[test]
    fn a_symlink_is_never_followed() {
        let root = tempdir("symlink");
        let profile = profile(&root);
        let outside = root.join("outside");
        fs::create_dir_all(&outside).expect("dir");
        fs::write(outside.join(format!("libfoo-{B}.rlib")), "x").expect("write");
        fs::remove_dir_all(profile.join("build")).expect("remove");
        std::os::unix::fs::symlink(&outside, profile.join("build")).expect("symlink");
        let stale = find(&profile, &hashes([A])).expect("find");
        assert!(stale.paths.iter().all(|p| !p.starts_with(profile.join("build"))));
        stale.delete().expect("delete");
        assert!(outside.join(format!("libfoo-{B}.rlib")).exists());
        let link = root.join("link");
        std::os::unix::fs::symlink(&profile, &link).expect("symlink");
        assert_eq!(find(&link, &hashes([A])).err().expect("refused").kind, Kind::Usage);
    }

    fn profile(root: &Path) -> PathBuf {
        let profile = root.join("debug");
        for (dir, name) in [
            ("deps", format!("libfoo-{A}.rlib")),
            ("deps", format!("libfoo-{B}.rlib")),
            ("deps", "mystery".to_owned()),
            ("build", format!("foo-{B}")),
            (".fingerprint", format!("foo-{A}")),
            (".fingerprint", format!("foo-{B}")),
            (".fingerprint", "new-style-name".to_owned()),
        ] {
            let path = profile.join(dir).join(name);
            fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            fs::write(&path, "x").expect("write");
        }
        profile
    }

    #[test]
    fn finds_what_has_another_hash_and_keeps_what_it_cannot_read() {
        let root = tempdir("finds");
        let profile = profile(&root);
        let stale = find(&profile, &hashes([A])).expect("find");
        let mut names: Vec<_> = stale.paths.iter().map(|p| p.strip_prefix(&profile).expect("under").display().to_string()).collect();
        names.sort();
        assert_eq!(names, [format!(".fingerprint/foo-{B}"), format!("build/foo-{B}"), format!("deps/libfoo-{B}.rlib")]);
        assert_eq!(stale.kept(), 4);
        assert_eq!(stale.delete().expect("delete"), (3, 3));
        assert!(profile.join("deps/mystery").exists() && profile.join(".fingerprint/new-style-name").exists());
        assert!(!profile.join(format!("build/foo-{B}")).exists());
    }

    #[test]
    fn refuses_to_guess_when_nothing_matches() {
        let root = tempdir("nothing");
        let profile = profile(&root);
        let err = find(&profile, &hashes(["2222222222222222"])).err().expect("refused");
        assert_eq!(err.kind, Kind::Prune);
        let err = find(&root, &hashes([])).err().expect("not a profile");
        assert_eq!(err.kind, Kind::Usage);
    }

    fn hashes<const N: usize>(hashes: [&str; N]) -> Used {
        Used { hashes: hashes.map(str::to_owned).into(), loose: Vec::new() }
    }

    #[test]
    fn a_binary_without_a_hash_keeps_the_file_it_links_to() {
        let root = tempdir("linked");
        let profile = profile(&root);
        fs::write(profile.join("deps/app-2222222222222222"), "bin").expect("write");
        fs::write(profile.join("deps/app-3333333333333333"), "old").expect("write");
        fs::hard_link(profile.join("deps/app-2222222222222222"), profile.join("app")).expect("link");
        let text = format!(
            "{{\"reason\":\"compiler-artifact\",\"filenames\":[\"{0}/app\"],\"executable\":\"{0}/app\"}}\n\
             {{\"reason\":\"compiler-artifact\",\"filenames\":[\"/t/libfoo-{A}.rlib\"]}}\n\
             {{\"reason\":\"build-finished\",\"success\":true}}\n",
            profile.display()
        );
        let used = messages(&text).expect("used");
        assert_eq!(used.loose.len(), 1);
        let names: Vec<_> = find(&profile, &used)
            .expect("find")
            .paths
            .iter()
            .map(|p| p.file_name().expect("name").to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"app-3333333333333333".to_owned()) && !names.contains(&"app-2222222222222222".to_owned()), "{names:?}");
    }

    /// Makes files, and their directories.
    fn touch(profile: &Path, paths: &[String]) {
        for path in paths {
            fs::create_dir_all(profile.join(path).parent().expect("parent")).expect("dir");
            fs::write(profile.join(path), "x").expect("write");
        }
    }

    fn deleted(profile: &Path, used: &Used) -> Vec<String> {
        let mut names: Vec<_> = find(profile, used)
            .expect("find")
            .paths
            .iter()
            .map(|p| p.strip_prefix(profile).expect("under").display().to_string())
            .collect();
        names.sort();
        names
    }

    const C: &str = "2222222222222222";

    /// Cargo 1.100: `build/<package>/<hash>/{fingerprint,out,run}`, with no `deps` and no `.fingerprint`.
    #[test]
    fn the_layout_of_cargo_1_100_is_judged_by_the_hash_dir() {
        let root = tempdir("split");
        let profile = root.join("debug");
        touch(
            &profile,
            &[
                format!("build/foo/{A}/out/libfoo-{A}.rlib"),
                format!("build/foo/{A}/fingerprint/lib-foo"),
                format!("build/foo/{B}/out/libfoo-{B}.rlib"),
                format!("build/foo/{C}/run/stdout"),
                format!("build/old/{B}/out/libold-{B}.rlib"),
                format!("build/old-too/{B}/out/x"),
                format!("build/old-too/{C}/out/x"),
                "build/foo/notes".to_owned(),
                "build/loose-file".to_owned(),
                "incremental/foo-1abc/s-1.lock".to_owned(),
                "examples/ex".to_owned(),
            ],
        );
        // `build/foo` has a file of its own, so only its stale units go; `old` has nothing else and goes whole.
        let text = format!(
            "{{\"reason\":\"compiler-artifact\",\"filenames\":[\"/t/debug/build/foo/{A}/out/libfoo-{A}.rlib\"]}}\n\
             {{\"reason\":\"build-script-executed\",\"out_dir\":\"/t/debug/build/foo/{C}/out\"}}\n\
             {{\"reason\":\"compiler-artifact\",\"filenames\":[\"/t/debug/build/old-too/{C}/out/x\"]}}\n\
             {{\"reason\":\"build-finished\",\"success\":true}}\n"
        );
        let used = messages(&text).expect("used");
        assert_eq!(used.hashes, HashSet::from([A.to_owned(), C.to_owned()]));
        let stale = find(&profile, &used).expect("find");
        let mut names: Vec<_> = stale.paths.iter().map(|p| p.strip_prefix(&profile).expect("under").display().to_string()).collect();
        names.sort();
        assert_eq!(names, [format!("build/foo/{B}"), "build/old".to_owned(), format!("build/old-too/{B}")]);
        // `notes`, `loose-file` and the units in use; `incremental` and `examples` are not looked at.
        assert_eq!(stale.kept(), 4);
        let (count, bytes) = stale.delete().expect("delete");
        assert_eq!((count, bytes), (3, 3));
        assert!(profile.join(format!("build/foo/{A}/out")).exists() && profile.join("build/foo/notes").exists());
        assert!(profile.join(format!("build/old-too/{C}")).exists() && !profile.join("build/old").exists());
        assert!(profile.join("incremental/foo-1abc/s-1.lock").exists() && profile.join("examples/ex").exists());
    }

    /// A bare hash is a unit's only under `build/<package>/`: a project directory named like one is not.
    #[test]
    fn a_bare_hash_outside_a_unit_directory_names_nothing() {
        let text = format!(
            "{{\"reason\":\"compiler-artifact\",\"filenames\":[\"/{B}/target/debug/libfoo-{A}.rlib\",\"/w/build/{B}/x\"]}}\n\
             {{\"reason\":\"build-finished\",\"success\":true}}\n"
        );
        let used = messages(&text).expect("used");
        assert_eq!(used.hashes, HashSet::from([A.to_owned()]));
        let only_bare = format!(
            "{{\"reason\":\"compiler-artifact\",\"filenames\":[\"/{B}/target/debug/foo\"]}}\n{{\"reason\":\"build-finished\",\"success\":true}}\n"
        );
        assert_eq!(messages(&only_bare).expect_err("no unit is named").kind, Kind::Prune);
    }

    /// Both layouts in one directory, as when an entry saved by one cargo is used by the next.
    #[test]
    fn a_directory_may_hold_both_layouts() {
        let root = tempdir("both");
        let profile = root.join("debug");
        touch(
            &profile,
            &[
                format!("deps/libfoo-{A}.rlib"),
                format!("deps/libfoo-{B}.rlib"),
                format!(".fingerprint/foo-{B}/lib-foo"),
                format!("build/foo-{B}/output"),
                format!("build/foo/{A}/out/x"),
                format!("build/foo/{B}/out/x"),
            ],
        );
        let names = deleted(&profile, &hashes([A]));
        assert_eq!(
            names,
            [format!(".fingerprint/foo-{B}"), format!("build/foo-{B}"), format!("build/foo/{B}"), format!("deps/libfoo-{B}.rlib")]
        );
    }

    /// Detected from the directory, so a layout of one profile doesn't decide for another.
    #[test]
    fn each_profile_directory_has_its_own_layout() {
        let root = tempdir("per-profile");
        touch(&root.join("debug"), &[format!("deps/libfoo-{A}.rlib"), format!("deps/libfoo-{B}.rlib")]);
        touch(&root.join("release"), &[format!("build/foo/{A}/out/x"), format!("build/foo/{B}/out/x")]);
        assert_eq!(deleted(&root.join("debug"), &hashes([A])), [format!("deps/libfoo-{B}.rlib")]);
        assert_eq!(deleted(&root.join("release"), &hashes([A])), [format!("build/foo/{B}")]);
    }

    #[test]
    fn nothing_that_matches_in_the_new_layout_is_exit_10() {
        let root = tempdir("split-nothing");
        touch(&root.join("debug"), &[format!("build/foo/{A}/out/x"), format!("build/bar/{B}/out/x")]);
        let err = find(&root.join("debug"), &hashes([C])).err().expect("refused");
        assert_eq!(err.kind, Kind::Prune);
        assert!(root.join(format!("debug/build/foo/{A}/out/x")).exists());
    }

    /// A symlink as a package, a unit or `build` itself is not followed: the target outside is never deleted.
    #[test]
    fn symlinks_in_the_new_layout_are_not_followed() {
        let root = tempdir("split-symlink");
        let profile = root.join("debug");
        touch(&profile, &[format!("build/foo/{A}/out/x"), format!("build/foo/{B}/out/x")]);
        touch(&root, &[format!("outside/foo/{B}/out/x"), "outside-unit/out/x".to_owned()]);
        std::os::unix::fs::symlink(root.join("outside"), profile.join("build/linked")).expect("symlink");
        std::os::unix::fs::symlink(root.join("outside-unit"), profile.join(format!("build/foo/{C}"))).expect("symlink");
        let stale = find(&profile, &hashes([A])).expect("find");
        assert_eq!(stale.paths, [profile.join(format!("build/foo/{B}"))]);
        stale.delete().expect("delete");
        assert!(root.join(format!("outside/foo/{B}/out/x")).exists() && root.join("outside-unit/out/x").exists());
        let linked = root.join("release");
        std::os::unix::fs::symlink(&profile, &linked).expect("symlink");
        assert_eq!(find(&linked, &hashes([A])).err().expect("refused").kind, Kind::Usage);
        // `build` as a symlink is skipped, and what is in `deps` is still judged.
        let other = root.join("other");
        touch(&other, &[format!("deps/libfoo-{A}.rlib"), format!("deps/libfoo-{B}.rlib")]);
        std::os::unix::fs::symlink(root.join("outside"), other.join("build")).expect("symlink");
        assert_eq!(deleted(&other, &hashes([A])), [format!("deps/libfoo-{B}.rlib")]);
        find(&other, &hashes([A])).expect("find").delete().expect("delete");
        assert!(root.join(format!("outside/foo/{B}/out/x")).exists());
    }

    /// A binary, an example and a cdylib are reported by a path with no hash: found through the hard link into `out`.
    #[test]
    fn a_file_without_a_hash_keeps_the_unit_it_links_to_in_the_new_layout() {
        let root = tempdir("split-link");
        let profile = root.join("debug");
        touch(
            &profile,
            &[format!("build/app/{A}/out/app-{A}"), format!("build/app/{B}/out/app-{B}"), format!("build/plug/{C}/out/libplug.so")],
        );
        fs::hard_link(profile.join(format!("build/app/{A}/out/app-{A}")), profile.join("app")).expect("link");
        fs::hard_link(profile.join(format!("build/plug/{C}/out/libplug.so")), profile.join("libplug.so")).expect("link");
        let text = format!(
            "{}{}{{\"reason\":\"build-finished\",\"success\":true}}\n",
            unit("app", "bin", "app", &profile.join("app").display().to_string()),
            unit("plug", "cdylib", "plug", &profile.join("libplug.so").display().to_string())
        );
        let used = messages(&text).expect("used");
        assert_eq!(used.loose.len(), 2);
        assert_eq!(deleted(&profile, &used), [format!("build/app/{B}")]);
    }

    /// With no link the unit's fingerprint decides, as in the older layout.
    #[test]
    fn a_unit_with_no_hash_and_no_link_is_kept_by_its_fingerprint() {
        let root = tempdir("split-name");
        let profile = root.join("debug");
        for (package, mark, hash) in [
            ("cd-lib", "lib-cd_lib", h(1)),
            ("cd-lib", "test-lib-cd_lib", h(2)),
            ("app", "bin-app", h(3)),
            ("app", "bin-app", h(4)),
            ("app", "bin-other", h(5)),
            ("my-docs", "doc-lib-my_docs", h(6)),
            ("my-docs", "lib-my_docs", h(7)),
        ] {
            touch(&profile, &[format!("build/{package}/{hash}/fingerprint/{mark}.json"), format!("build/{package}/{hash}/out/x")]);
        }
        // No fingerprint to read: it may be the one.
        touch(&profile, &[format!("build/cd-lib/{}/out/x", h(8)), format!("build/keep/{KEEP}/out/x")]);
        let used = command(&[
            unit("cd-lib", "cdylib", "cd_lib", "/w/target/debug/libcd_lib.so"),
            unit("app", "bin", "app", "/w/target/debug/app"),
            unit("my-docs", "lib", "my_docs", "/w/target/doc/my_docs/index.html"),
        ]);
        assert_eq!(deleted_hashes(&profile, &used), [h(2), h(5), h(7)]);
    }

    fn tempdir(name: &str) -> PathBuf {
        // `CARGO_TARGET_TMPDIR`, found as `code.rs` does.
        let exe = std::env::current_exe().expect("the test's path");
        let dir = exe.ancestors().nth(3).expect("target").join(format!("tmp/prune-{name}-{}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir).expect("tempdir");
        dir
    }
}
