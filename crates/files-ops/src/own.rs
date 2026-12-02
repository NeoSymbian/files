// SPDX-License-Identifier: Apache-2.0
//! D4: Files as the owner of its own data (docs neoui-shell/settings-data.md D4, protocol.md "Owner work"): what it
//! keeps in [`HOME`] counted as cache or data for Settings → Apps → Files, and what each clear scope deletes. The
//! user's documents, downloads and the Recycle bin are never in it.

use crate::delete::DeleteTree;
use crate::store::HOME;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use neo_fs::{Error, Fs, Result, path};

/// `wire::scope::CACHE`: the thumbnails and the files opened from archives.
pub const CACHE: u32 = 1 << 1;
/// `wire::scope::FILES_INDEX`: recent, favourites, the search index and the places in books, PDFs and clips.
pub const FILES_INDEX: u32 = 1 << 8;
/// Every scope Files clears.
pub const OFFERED: u32 = CACHE | FILES_INDEX;

/// The cache's folders under [`HOME`] (`pics::CACHE`, `archive::OPEN_CACHE`).
const CACHE_DIRS: [&str; 2] = ["thumbs\\", "open\\"];
/// [`FILES_INDEX`]'s files under [`HOME`].
const INDEX_FILES: [&str; 6] = [
    "recent.dat",
    "favs.dat",
    "index.dat",
    "books.dat",
    "pdfs.dat",
    "videos.dat",
];

/// Bytes on C: (the only drive [`HOME`] is on).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub data: u64,
    pub cache: u64,
}

/// What [`HOME`] holds now; nothing there yet is zero.
pub fn measure(fs: &impl Fs) -> Result<Usage> {
    let mut u = Usage::default();
    let mut todo = alloc::vec![String::from(HOME)];
    while let Some(dir) = todo.pop() {
        let list = match fs.read_dir(&dir) {
            Ok(l) => l,
            Err(Error::NotFound | Error::PathNotFound) => continue,
            Err(e) => return Err(e),
        };
        let cache = CACHE_DIRS
            .iter()
            .any(|c| dir.starts_with(&format!("{HOME}{c}")));
        for e in list {
            if e.is_dir() {
                todo.push(path::join_dir(&dir, &e.name));
            } else if cache {
                u.cache += e.size;
            } else {
                u.data += e.size;
            }
        }
    }
    Ok(u)
}

/// Delete what `scope` (a non-empty subset of [`OFFERED`]) names; already gone counts as done. `KErrNotSupported`
/// for any other scope, before anything is deleted.
pub fn clear(fs: &impl Fs, scope: u32) -> Result<()> {
    if scope == 0 || scope & !OFFERED != 0 {
        return Err(Error::Other(-5));
    }
    let mut paths: Vec<String> = Vec::new();
    if scope & FILES_INDEX != 0 {
        for f in INDEX_FILES {
            // a write cut short leaves its `.~part` (store::write)
            paths.push(format!("{HOME}{f}"));
            paths.push(format!("{HOME}{f}.~part"));
        }
    }
    if scope & CACHE != 0 {
        paths.extend(CACHE_DIRS.iter().map(|d| format!("{HOME}{d}")));
    }
    DeleteTree::new(paths).run(fs).map(drop)
}
