// SPDX-License-Identifier: Apache-2.0
// D4: Files as the owner of its private folder: what it counts as cache and as data, and what each clear scope takes.
use files_ops::own::{self, CACHE, FILES_INDEX, OFFERED};
use neo_fs::Fs;
use neo_fs::fake::MemFs;

const HOME: &str = "C:\\private\\e0006001\\";

fn fixture() -> MemFs {
    let fs = MemFs::new();
    fs.add_drive('C', 64 << 20, false, false);
    fs.add_drive('E', 64 << 20, false, true);
    for (name, n) in [
        ("recent.dat", 10),
        ("favs.dat", 20),
        ("index.dat", 300),
        ("books.dat", 4),
        ("pdfs.dat", 5),
        ("videos.dat", 6),
        ("thumbs\\a.thb", 1000),
        ("thumbs\\deep\\b.thb", 2000),
        ("open\\add.vcf", 7),
        ("other.bin", 50),
    ] {
        fs.add_file(&format!("{HOME}{name}"), &vec![1; n]).unwrap();
    }
    // the user's files and the Recycle bin are never Files' own data
    fs.add_file("C:\\Data\\notes.txt", b"mine").unwrap();
    fs.add_file("C:\\.trash\\1", b"binned").unwrap();
    fs.add_file("E:\\Music\\song.mp3", b"song").unwrap();
    fs
}

#[test]
fn measures_cache_and_data() {
    let fs = fixture();
    let u = own::measure(&fs).unwrap();
    assert_eq!(u.cache, 1000 + 2000 + 7);
    assert_eq!(u.data, 10 + 20 + 300 + 4 + 5 + 6 + 50);
}

#[test]
fn nothing_yet_is_zero() {
    let fs = MemFs::new();
    fs.add_drive('C', 64 << 20, false, false);
    assert_eq!(own::measure(&fs).unwrap(), own::Usage::default());
}

#[test]
fn clear_cache_keeps_the_rest() {
    let fs = fixture();
    own::clear(&fs, CACHE).unwrap();
    assert!(fs.entry(&format!("{HOME}thumbs\\")).is_err());
    assert!(fs.entry(&format!("{HOME}open\\")).is_err());
    assert!(fs.entry(&format!("{HOME}recent.dat")).is_ok());
    let u = own::measure(&fs).unwrap();
    assert_eq!((u.cache, u.data), (0, 395));
}

#[test]
fn clear_index_keeps_cache_and_user_files() {
    let fs = fixture();
    own::clear(&fs, FILES_INDEX).unwrap();
    for f in [
        "recent.dat",
        "favs.dat",
        "index.dat",
        "books.dat",
        "pdfs.dat",
        "videos.dat",
    ] {
        assert!(fs.entry(&format!("{HOME}{f}")).is_err(), "{f}");
    }
    let u = own::measure(&fs).unwrap();
    // other.bin isn't named by any scope: it stays
    assert_eq!((u.cache, u.data), (3007, 50));
    for f in [
        "C:\\Data\\notes.txt",
        "C:\\.trash\\1",
        "E:\\Music\\song.mp3",
    ] {
        assert!(fs.entry(f).is_ok(), "{f}");
    }
}

#[test]
fn clear_both_and_again() {
    let fs = fixture();
    own::clear(&fs, OFFERED).unwrap();
    // already gone counts as done
    own::clear(&fs, OFFERED).unwrap();
    let u = own::measure(&fs).unwrap();
    assert_eq!((u.cache, u.data), (0, 50));
}

#[test]
fn other_scopes_are_refused() {
    let fs = fixture();
    assert!(own::clear(&fs, 0).is_err());
    assert!(own::clear(&fs, 1).is_err());
    assert!(own::clear(&fs, OFFERED | 1 << 2).is_err());
    assert_eq!(own::measure(&fs).unwrap().cache, 3007);
}
