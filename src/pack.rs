//! Packs a cache entry the way `actions/cache` does: a tar.zst whose names are relative to the workspace, `..` and all.
//! What a restore would refuse is refused here too: a saved entry can't be replaced.

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, Metadata};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::thread;
use std::time::UNIX_EPOCH;

use tar::{Builder, EntryType, Header};

use crate::failure::{Failure, Kind};
use crate::place::{Places, normal};

/// Writes what is at the places to `to`. A place that isn't there is left out; none at all is an error.
pub(crate) fn pack(places: &Places, workspace: &Path, to: &File) -> Result<(), Failure> {
    let archive = |e: io::Error| Failure::new(Kind::Disk, format!("writing the archive: {e}"));
    let tops = places.tops(names).map_err(|e| Failure::new(Kind::Disk, e))?;
    let mut zstd = zstd::Encoder::new(to, 3).map_err(archive)?;
    zstd.include_checksum(true).map_err(archive)?;
    let threads = thread::available_parallelism().map_or(1, |n| u32::try_from(n.get()).unwrap_or(1));
    zstd.multithread(threads).map_err(archive)?;
    let mut packer = Packer { places, workspace: normal(workspace), tar: Builder::new(zstd), links: HashMap::new() };
    let mut some = false;
    for top in tops {
        match top.symlink_metadata() {
            Ok(meta) => packer.tree(&top, &meta)?,
            Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => continue,
            Err(e) => return Err(disk(&top, &e)),
        }
        some = true;
    }
    if !some {
        return Err(Failure::new(Kind::Damaged, "none of its paths is there"));
    }
    packer.tar.into_inner().and_then(zstd::Encoder::finish).map_err(archive)?;
    Ok(())
}

/// The names in a directory, in order. None in one that isn't there.
pub(crate) fn names(dir: &Path) -> Result<Vec<std::ffi::OsString>, String> {
    let read = || fs::read_dir(dir)?.map(|child| Ok(child?.file_name())).collect::<io::Result<Vec<_>>>();
    match read() {
        Ok(mut names) => {
            names.sort_unstable();
            Ok(names)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("{}: {e}", dir.display())),
    }
}

struct Packer<'a, W: Write> {
    places: &'a Places,
    workspace: PathBuf,
    tar: Builder<W>,
    /// The name of each file that has more than one, by device and inode. cargo links what it builds into `deps`.
    links: HashMap<(u64, u64), PathBuf>,
}

impl<W: Write> Packer<'_, W> {
    fn tree(&mut self, path: &Path, meta: &Metadata) -> Result<(), Failure> {
        self.entry(path, meta)?;
        if !meta.is_dir() {
            return Ok(());
        }
        let names = names(path).map_err(|e| Failure::new(Kind::Disk, e))?;
        // cargo writes this file into a target directory, and `tmp` beside it is for tests alone.
        let is_target = names.iter().any(|name| name == ".rustc_info.json");
        for name in names {
            if is_target && name == "tmp" {
                continue;
            }
            let child = path.join(name);
            let meta = child.symlink_metadata().map_err(|e| disk(&child, &e))?;
            self.tree(&child, &meta)?;
        }
        Ok(())
    }

    fn entry(&mut self, path: &Path, meta: &Metadata) -> Result<(), Failure> {
        let failed = |e: io::Error| disk(path, &e);
        let name = relative(path, &self.workspace);
        let mut header = Header::new_ustar();
        header.set_metadata(meta);
        header.set_size(0);
        let mut link = None;
        let kind = meta.file_type();
        let entry_type = if kind.is_dir() {
            EntryType::Directory
        } else if kind.is_symlink() {
            let target = fs::read_link(path).map_err(failed)?;
            if !self.places.locate(path).is_some_and(|spot| self.places.link_stays(&spot, &target)) {
                return Err(refused(format_args!("{} leads to {}, outside the entry's paths", path.display(), target.display())));
            }
            link = Some(target);
            EntryType::Symlink
        } else if !kind.is_file() {
            return Err(refused(format_args!("{} is no file, directory or symlink", path.display())));
        } else if let Some(first) = self.links.get(&(meta.dev(), meta.ino())) {
            link = Some(first.clone());
            EntryType::Link
        } else {
            if meta.nlink() > 1 {
                self.links.insert((meta.dev(), meta.ino()), name.clone());
            }
            header.set_size(meta.len());
            EntryType::Regular
        };
        header.set_entry_type(entry_type);
        // The header has no room for a long name, and tar's own writer refuses `..`: readers take these instead.
        let when = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).unwrap_or_default();
        header.set_mtime(when.as_secs());
        let mtime = format!("{}.{:09}", when.as_secs(), when.subsec_nanos());
        let mut pax = vec![("mtime", mtime.as_bytes()), ("path", name.as_os_str().as_bytes())];
        if let Some(link) = &link {
            pax.push(("linkpath", link.as_os_str().as_bytes()));
        }
        self.tar.append_pax_extensions(pax).map_err(failed)?;
        if let Some(ustar) = header.as_ustar_mut() {
            fill(&mut ustar.name, &name);
            fill(&mut ustar.linkname, link.as_deref().unwrap_or(Path::new("")));
        }
        header.set_cksum();
        if entry_type != EntryType::Regular {
            return self.tar.append(&header, io::empty()).map_err(failed);
        }
        let mut file = Exactly { file: File::open(path).map_err(failed)?, left: meta.len() };
        self.tar.append(&header, &mut file).map_err(failed)
    }
}

/// A file as long as its header says. One that shrinks or grows meanwhile would shift all that follows it.
struct Exactly {
    file: File,
    left: u64,
}

impl io::Read for Exactly {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read(buf)?;
        let left = self.left.checked_sub(n as u64).filter(|left| n > 0 || buf.is_empty() || *left == 0);
        self.left = left.ok_or_else(|| io::Error::other("it changed while it was read"))?;
        Ok(n)
    }
}

/// As much of a path as the header's field takes.
fn fill(field: &mut [u8], path: &Path) {
    let bytes = path.as_os_str().as_bytes();
    let length = bytes.len().min(field.len());
    field.fill(0);
    field[..length].copy_from_slice(&bytes[..length]);
}

/// `path` as seen from `from`, both absolute and without `..`.
fn relative(path: &Path, from: &Path) -> PathBuf {
    let shared = path.components().zip(from.components()).take_while(|(a, b)| a == b).count();
    let up = from.components().skip(shared).map(|_| Component::ParentDir);
    up.chain(path.components().skip(shared)).collect()
}

fn disk(path: &Path, e: &io::Error) -> Failure {
    Failure::new(Kind::Disk, format!("{}: {e}", path.display()))
}

fn refused(what: impl fmt::Display) -> Failure {
    Failure::new(Kind::Outside, format!("{what}: every restore would refuse the entry. Delete it before this step"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_a_path_from_the_workspace() {
        let from = Path::new("/home/runner/work/app/app");
        for (path, name) in [
            ("/home/runner/work/app/app/target", "target"),
            ("/home/runner/.rustup/toolchains/1.99.1-x", "../../../.rustup/toolchains/1.99.1-x"),
            ("/home/runner/work/app/app2", "../app2"),
            ("/opt/tool", "../../../../../opt/tool"),
        ] {
            assert_eq!(relative(Path::new(path), from), Path::new(name));
        }
    }
}
