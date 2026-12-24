//! One file to the cache service's storage, in blocks sent side by side. Never prints the URL: a signed one is a credential.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ureq::Agent;

use crate::download::{Miss, refused, transport, with_retries};

/// Requests in flight for one file. Each holds one block in memory.
const WORKERS: usize = 8;
/// Azure takes 50,000 blocks a file: 800 GB of these.
const BLOCK: u64 = 16 * 1024 * 1024;
/// For one block, so that a connection that stalls ends.
const SEND: Duration = Duration::from_mins(2);

/// Sends `size` bytes of `file` to the signed `url`. Nothing is there until the list of blocks is, which goes last.
pub(crate) fn send(agent: &Agent, url: &str, file: &File, size: u64) -> Result<(), String> {
    let blocks = size.div_ceil(BLOCK);
    let (next, failed) = (AtomicU64::new(0), OnceLock::new());
    thread::scope(|s| {
        for _ in 0..WORKERS {
            s.spawn(|| {
                while failed.get().is_none() {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= blocks {
                        return;
                    }
                    if let Err(why) = block(agent, url, file, size, index) {
                        let _ = failed.set(why);
                    }
                }
            });
        }
    });
    if let Some(why) = failed.into_inner() {
        return Err(why);
    }
    let mut list = "<?xml version=\"1.0\" encoding=\"utf-8\"?><BlockList>".to_owned();
    for index in 0..blocks {
        list.extend(["<Latest>", &id(index), "</Latest>"]);
    }
    list.push_str("</BlockList>");
    with_retries(|| put(agent, &format!("{url}&comp=blocklist"), list.as_bytes()))
}

fn block(agent: &Agent, url: &str, file: &File, size: u64, index: u64) -> Result<(), String> {
    let start = index * BLOCK;
    let length = usize::try_from(BLOCK.min(size - start)).map_err(|e| e.to_string())?;
    let mut bytes = vec![0; length];
    file.read_exact_at(&mut bytes, start).map_err(|e| format!("reading the archive: {e}"))?;
    // `=` and `+` mean something in a query.
    let id = id(index).replace('=', "%3D").replace('+', "%2B").replace('/', "%2F");
    with_retries(|| put(agent, &format!("{url}&comp=block&blockid={id}"), &bytes))
}

/// All ids of a file must be equally long.
fn id(index: u64) -> String {
    STANDARD.encode(format!("{index:08}"))
}

fn put(agent: &Agent, url: &str, bytes: &[u8]) -> Result<(), Miss> {
    let put = agent.put(url).header("Content-Type", "application/octet-stream");
    let res = put.config().timeout_send_body(Some(SEND)).build().send(bytes).map_err(|e| transport(&e))?;
    match res.status().as_u16() {
        201 => Ok(()),
        status => Err(refused(status)),
    }
}
