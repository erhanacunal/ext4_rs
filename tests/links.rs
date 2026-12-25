//! Hard and symbolic links.

mod common;

use common::*;
use ext4_rs::*;

async fn fresh(mib: u64, uuid: u8) -> Ext4<MemDisk> {
    let mut d = MemDisk::new(mib);
    format(&mut d, &FormatOptions { uuid: [uuid; 16], inodes_per_group: 512, journal_blocks: 1024, ..Default::default() }).await.unwrap();
    Ext4::mount(d, MountOptions::default()).await.unwrap()
}

async fn put(fs: &mut Ext4<MemDisk>, path: &str, data: &[u8]) -> Ino {
    let ino = fs.create(path).await.unwrap();
    assert_eq!(fs.write_at(ino, 0, data).await.unwrap(), data.len());
    ino
}

async fn get(fs: &mut Ext4<MemDisk>, path: &str) -> Vec<u8> {
    let ino = fs.lookup(path).await.unwrap().unwrap();
    let mut buf = vec![0u8; fs.metadata(ino).await.unwrap().size as usize];
    fs.read_at(ino, 0, &mut buf).await.unwrap();
    buf
}

async fn links(fs: &mut Ext4<MemDisk>, path: &str) -> u32 {
    let ino = fs.lookup_no_follow(path).await.unwrap().unwrap();
    fs.metadata(ino).await.unwrap().links
}

async fn finish(mut fs: Ext4<MemDisk>, name: &str) -> MemDisk {
    let r = fs.check().await.unwrap();
    assert!(r.problems.is_empty(), "{:?}", r.problems);
    let d = fs.unmount().await.unwrap();
    fsck_clean(&d, name);
    d
}

#[test]
fn hard_links_share_a_file() {
    block_on(async {
        let mut fs = fresh(140, 21).await;
        let free = fs.stats();
        fs.mkdir("/d").await.unwrap();
        let ino = put(&mut fs, "/a", &pattern(1, 50_000)).await;
        fs.hard_link("/a", "/d/b").await.unwrap();
        fs.hard_link("/d/b", "/c").await.unwrap();
        assert_eq!(fs.lookup("/d/b").await.unwrap(), Some(ino));
        assert_eq!(links(&mut fs, "/a").await, 3);
        let r = fs.check().await.unwrap();
        assert!(r.problems.is_empty(), "{:?}", r.problems);
        assert_eq!((r.files, r.bytes), (1, 50_000));
        fsck_clean(&fs.device().clone(), "hard-links");

        assert_eq!(fs.hard_link("/d", "/e").await, Err(Error::IsDir));
        assert_eq!(fs.hard_link("/a", "/c").await, Err(Error::Exists));
        assert_eq!(fs.hard_link("/a", "/d").await, Err(Error::Exists));
        assert_eq!(fs.hard_link("/nope", "/e").await, Err(Error::NotFound));
        assert_eq!(fs.hard_link("/a", "/nope/e").await, Err(Error::NotFound));

        // Between two names of one file, a rename does nothing.
        fs.rename("/a", "/c").await.unwrap();
        assert_eq!(links(&mut fs, "/a").await, 3);
        // Removing or replacing a name leaves the others.
        fs.remove("/a").await.unwrap();
        put(&mut fs, "/new", b"new").await;
        fs.rename("/new", "/c").await.unwrap();
        assert_eq!(get(&mut fs, "/c").await, b"new");
        assert_eq!(links(&mut fs, "/d/b").await, 1);
        assert!(get(&mut fs, "/d/b").await == pattern(1, 50_000));
        let r = fs.check().await.unwrap();
        assert!(r.problems.is_empty(), "{:?}", r.problems);

        // The last name frees everything.
        for p in ["/d/b", "/c", "/d"] {
            fs.remove(p).await.unwrap();
        }
        let now = fs.stats();
        assert_eq!((now.free_blocks, now.free_inodes), (free.free_blocks, free.free_inodes));
        finish(fs, "hard-links-gone").await;
    })
}

#[test]
fn hard_link_limit() {
    block_on(async {
        let mut fs = fresh(140, 22).await;
        fs.create("/f").await.unwrap();
        // Spread over directories, which are searched linearly.
        for i in 0..64_999 {
            if i % 500 == 0 {
                fs.mkdir(&format!("/d{}", i / 500)).await.unwrap();
            }
            fs.hard_link("/f", &format!("/d{}/{}", i / 500, i)).await.unwrap();
        }
        assert_eq!(links(&mut fs, "/f").await, 65_000);
        assert_eq!(fs.hard_link("/f", "/more").await, Err(Error::TooManyLinks));
        fs.remove("/d0/0").await.unwrap();
        fs.hard_link("/f", "/more").await.unwrap();
        finish(fs, "hard-link-limit").await;
    })
}

#[test]
fn symlink_targets_roundtrip() {
    block_on(async {
        let mut fs = fresh(140, 23).await;
        let free = fs.stats();
        // 59 bytes is the last that fits in the inode, 4095 the longest.
        let lengths = [1usize, 58, 59, 60, 61, 4094, 4095];
        for len in lengths {
            let path = format!("/l{}", len);
            let before = fs.stats().free_blocks;
            let ino = fs.symlink(&"t".repeat(len), &path).await.unwrap();
            assert_eq!(before - fs.stats().free_blocks, (len > 59) as u64, "{}", len);
            assert_eq!(fs.lookup_no_follow(&path).await.unwrap(), Some(ino));
            let m = fs.metadata(ino).await.unwrap();
            assert_eq!((m.kind, m.size, m.links), (Kind::Symlink, len as u64, 1));
        }
        for bad in [String::new(), "t".repeat(4096), "a\0b".into()] {
            assert_eq!(fs.symlink(&bad, "/bad").await, Err(Error::BadTarget));
        }
        assert_eq!(fs.symlink("x", "/l1").await, Err(Error::Exists));
        let r = fs.check().await.unwrap();
        assert!(r.problems.is_empty(), "{:?}", r.problems);
        assert_eq!((r.files, r.symlinks), (0, lengths.len() as u32));
        let d = finish(fs, "symlinks").await;

        let mut fs = Ext4::mount(d, MountOptions::default()).await.unwrap();
        let mut kinds = Vec::new();
        fs.read_dir(ROOT_INO, |e| {
            if e.name.starts_with(b"l") && e.name != b"lost+found" {
                kinds.push(e.kind);
            }
            true
        })
        .await
        .unwrap();
        assert_eq!(kinds, [Kind::Symlink; 7]);
        for len in lengths {
            let path = format!("/l{}", len);
            let ino = fs.lookup_no_follow(&path).await.unwrap().unwrap();
            assert_eq!(fs.read_link(ino).await.unwrap(), "t".repeat(len).as_bytes());
            assert!(fs.read_at(ino, 0, &mut [0; 8]).await.is_err());
            fs.remove(&path).await.unwrap();
        }
        assert!(fs.read_link(ROOT_INO).await.is_err());
        let now = fs.stats();
        assert_eq!((now.free_blocks, now.free_inodes), (free.free_blocks, free.free_inodes));
        finish(fs, "symlinks-gone").await;
    })
}

#[test]
fn paths_follow_symlinks() {
    block_on(async {
        let mut fs = fresh(140, 24).await;
        fs.mkdir("/a").await.unwrap();
        fs.mkdir("/a/b").await.unwrap();
        fs.mkdir("/z").await.unwrap();
        let f = put(&mut fs, "/a/b/f", b"contents").await;
        let long = format!("{}a/b", "./".repeat(100));
        for (target, link) in [
            ("/a/b", "/abs"),
            ("../a//b/", "/z/rel"),
            (long.as_str(), "/long"),
            ("abs/f", "/file"),
            ("../../../..", "/a/up"),
            ("file", "/chain"),
            ("gone", "/dangling"),
            ("gone/x", "/dangling2"),
            ("a/b/f/x", "/notdir"),
        ] {
            fs.symlink(target, link).await.unwrap();
        }
        // `..` in a target is the parent of where the link led, not of its name.
        fs.symlink("abs/../b/f", "/physical").await.unwrap();
        for p in ["/abs/f", "/z/rel/f", "/long/f", "/file", "/chain", "/a/up/z/rel/f", "/physical"] {
            assert_eq!(fs.lookup(p).await, Ok(Some(f)), "{}", p);
        }
        assert_eq!(fs.lookup("/a/up").await, Ok(Some(ROOT_INO)));
        assert_ne!(fs.lookup_no_follow("/file").await, Ok(Some(f)));
        assert_eq!(fs.lookup_no_follow("/abs/f").await, Ok(Some(f)));
        assert_eq!(fs.lookup("/dangling").await, Ok(None));
        assert_eq!(fs.lookup("/dangling/x").await, Err(Error::NotFound));
        assert_eq!(fs.lookup("/dangling2").await, Err(Error::NotFound));
        assert_eq!(fs.lookup("/notdir").await, Err(Error::NotDir));
        assert_eq!(fs.lookup("/file/x").await, Err(Error::NotDir));
        // Still refused in a path itself.
        assert_eq!(fs.lookup("/a/../a").await, Err(Error::BadName));

        // Changes go through links on the way, but act on the last name itself.
        put(&mut fs, "/abs/g", b"g").await;
        assert_eq!(get(&mut fs, "/a/b/g").await, b"g");
        fs.mkdir("/z/rel/sub").await.unwrap();
        assert_eq!(fs.create("/dangling").await, Err(Error::Exists));
        assert_eq!(fs.rename("/a", "/abs/sub/a").await, Err(Error::BadName));
        fs.hard_link("/file", "/file2").await.unwrap();
        assert_eq!(links(&mut fs, "/file2").await, 2);
        assert_eq!(links(&mut fs, "/a/b/f").await, 1);
        fs.rename("/file2", "/z/moved").await.unwrap();
        fs.rename("/abs/g", "/chain").await.unwrap(); // replaces the link, not /a/b/f
        assert_eq!(get(&mut fs, "/chain").await, b"g");
        fs.rename("/dangling", "/long").await.unwrap(); // a long target's block is freed
        fs.remove("/abs").await.unwrap();
        assert_eq!(get(&mut fs, "/a/b/f").await, b"contents");
        assert_eq!(fs.lookup("/file").await, Err(Error::NotFound));
        finish(fs, "symlink-paths").await;
    })
}

#[test]
fn symlink_loops_end() {
    block_on(async {
        let mut fs = fresh(140, 25).await;
        fs.symlink("loop", "/loop").await.unwrap();
        fs.symlink("pong/x", "/ping").await.unwrap();
        fs.symlink("/ping/x", "/pong").await.unwrap();
        for p in ["/loop", "/loop/x", "/ping"] {
            assert_eq!(fs.lookup(p).await, Err(Error::LinkLoop), "{}", p);
        }
        assert_eq!(fs.create("/loop/x").await, Err(Error::LinkLoop));
        // 40 links are followed, as on Linux, 41 are not.
        let f = fs.create("/s0").await.unwrap();
        for i in 1..=41 {
            fs.symlink(&format!("s{}", i - 1), &format!("/s{}", i)).await.unwrap();
        }
        assert_eq!(fs.lookup("/s40").await, Ok(Some(f)));
        assert_eq!(fs.lookup("/s41").await, Err(Error::LinkLoop));
        finish(fs, "symlink-loops").await;
    })
}

#[test]
fn links_on_a_full_device() {
    block_on(async {
        let mut fs = fresh(140, 26).await;
        let ino = fs.create("/big").await.unwrap();
        let chunk = pattern(9, 1 << 20);
        let mut at = 0;
        while let Ok(n @ 1..) = fs.write_at(ino, at, &chunk).await {
            at += n as u64;
        }
        fs.sync().await.unwrap();
        // A long target needs a block: refused, and the file system stays usable.
        assert_eq!(fs.symlink(&"t".repeat(100), "/long").await, Err(Error::NoSpace));
        fs.symlink("big", "/short").await.unwrap();
        fs.hard_link("/big", "/big2").await.unwrap();
        assert_eq!(fs.lookup("/short").await, Ok(Some(ino)));
        finish(fs, "links-full").await;
    })
}
