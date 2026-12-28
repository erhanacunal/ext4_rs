mod common;

use common::*;
use ext4_rs::*;

fn options(uuid: u8) -> FormatOptions {
    FormatOptions {
        uuid: [uuid, 2, 3, 4, 5, 6, 0x47, 8, 0x89, 10, 11, 12, 13, 14, 15, 16],
        label: *b"ext4rs-test\0\0\0\0\0",
        inodes_per_group: 512,
        journal_blocks: 1024,
    }
}

async fn fresh(mib: u64, uuid: u8) -> MemDisk {
    let mut d = MemDisk::new(mib);
    format(&mut d, &options(uuid)).await.unwrap();
    d
}

async fn mount(d: MemDisk) -> Ext4<MemDisk> {
    Ext4::mount(d, MountOptions::default()).await.unwrap()
}

#[test]
fn format_is_clean() {
    block_on(async {
        // 5 groups (0, 1 and 3 with superblock copies), the last one short.
        let d = fresh(600, 1).await;
        fsck_clean(&d, "format");
        let fs = mount(d).await;
        let stats = fs.stats();
        assert_eq!(stats.inodes, 5 * 512);
        let d = fs.unmount().await.unwrap();
        fsck_clean(&d, "format-mounted");
    })
}

#[test]
fn files_roundtrip() {
    block_on(async {
        let mut fs = mount(fresh(300, 2).await).await;
        fs.mkdir("/a").await.unwrap();
        fs.mkdir("/a/b").await.unwrap();
        let sizes = [0usize, 1, 4095, 4096, 4097, 100_000, 1 << 20, (5 << 20) + 3];
        for (i, &size) in sizes.iter().enumerate() {
            let path = format!("/a/b/f{}.bin", i);
            let ino = fs.create(&path).await.unwrap();
            let data = pattern(i as u64, size);
            // In uneven pieces.
            let mut at = 0;
            let mut step = 777;
            while at < size {
                let n = step.min(size - at);
                assert_eq!(fs.write_at(ino, at as u64, &data[at..at + n]).await.unwrap(), n);
                at += n;
                step = step * 3 % 300_000 + 1;
            }
            let mut back = vec![0u8; size + 10];
            assert_eq!(fs.read_at(ino, 0, &mut back).await.unwrap(), size);
            assert!(back[..size] == data[..], "file {}", i);
            assert_eq!(fs.metadata(ino).await.unwrap().size, size as u64);
        }
        assert_eq!(fs.create("/a/b/f1.bin").await, Err(Error::Exists));
        assert_eq!(fs.lookup("/a/nope").await.unwrap(), None);
        assert_eq!(fs.lookup("/nope/x").await, Err(Error::NotFound));
        let mut names = Vec::new();
        let b = fs.lookup("/a/b").await.unwrap().unwrap();
        fs.read_dir(b, |e| {
            names.push(String::from_utf8(e.name.to_vec()).unwrap());
            true
        }).await
        .unwrap();
        assert_eq!(names.len(), sizes.len());
        let d = fs.unmount().await.unwrap();
        fsck_clean(&d, "roundtrip");
        if have_e2fsprogs() {
            for (i, &size) in sizes.iter().enumerate() {
                let got = debugfs_cat(&d, "roundtrip", &format!("/a/b/f{}.bin", i));
                assert!(got == pattern(i as u64, size), "debugfs file {}", i);
            }
        }
        // And again after a remount.
        let mut fs = mount(d).await;
        let ino = fs.lookup("/a/b/f7.bin").await.unwrap().unwrap();
        let mut back = vec![0u8; (5 << 20) + 3];
        fs.read_at(ino, 0, &mut back).await.unwrap();
        assert!(back == pattern(7, (5 << 20) + 3));
    })
}

/// A directory read in parts while what was read is removed, and more is added.
#[test]
fn directories_read_in_parts() {
    block_on(async {
        let mut fs = mount(fresh(200, 3).await).await;
        let d = fs.mkdir("/d").await.unwrap();
        for i in 0..500 {
            fs.create(&format!("/d/a-rather-long-file-name-number-{:04}.txt", i)).await.unwrap();
        }
        let (mut from, mut seen) = (0, Vec::new());
        loop {
            let mut part = Vec::new();
            fs.read_dir_from(d, from, |e| {
                assert!(e.place >= from);
                part.push((String::from_utf8(e.name.to_vec()).unwrap(), e.place));
                part.len() < 7
            }).await
            .unwrap();
            let Some(last) = part.last() else { break };
            from = last.1 + 1;
            for (name, _) in part {
                fs.remove(&format!("/d/{name}")).await.unwrap();
                seen.push(name);
            }
            // Goes to a place that was read: not seen, and in nobody's way.
            if seen.len() < 200 {
                fs.create(&format!("/d/n{}", seen.len())).await.unwrap();
            }
        }
        seen.retain(|name| name.starts_with('a'));
        seen.sort();
        assert_eq!(seen.len(), 500);
        seen.dedup();
        assert_eq!(seen.len(), 500);
        fs.read_dir_from(d, u64::MAX, |_| panic!("an entry")).await.unwrap();
        let d = fs.unmount().await.unwrap();
        fsck_clean(&d, "in-parts");
    })
}

#[test]
fn directories_grow_and_shrink() {
    block_on(async {
        let mut fs = mount(fresh(200, 3).await).await;
        fs.mkdir("/d").await.unwrap();
        for i in 0..600 {
            let ino = fs.create(&format!("/d/a-rather-long-file-name-number-{:04}.txt", i)).await.unwrap();
            fs.write_at(ino, 0, format!("file {}", i).as_bytes()).await.unwrap();
        }
        for i in (0..600).step_by(2) {
            fs.remove(&format!("/d/a-rather-long-file-name-number-{:04}.txt", i)).await.unwrap();
        }
        for i in (1..600).step_by(4) {
            fs.rename(&format!("/d/a-rather-long-file-name-number-{:04}.txt", i), &format!("/d/r{}", i)).await.unwrap();
        }
        fs.mkdir("/e").await.unwrap();
        fs.rename("/d/r1", "/e/moved").await.unwrap();
        fs.mkdir("/d/sub").await.unwrap();
        fs.rename("/d/sub", "/e/sub").await.unwrap();
        assert_eq!(fs.rename("/e", "/e/sub/x").await, Err(Error::BadName));
        // Replace an existing file.
        fs.rename("/d/r5", "/e/moved").await.unwrap();
        let ino = fs.lookup("/e/moved").await.unwrap().unwrap();
        let mut buf = [0u8; 16];
        let n = fs.read_at(ino, 0, &mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"file 5");
        assert_eq!(fs.remove("/e").await, Err(Error::NotEmpty));
        let mut count = 0;
        let d = fs.lookup("/d").await.unwrap().unwrap();
        fs.read_dir(d, |_| {
            count += 1;
            true
        }).await
        .unwrap();
        assert_eq!(count, 300 - 2);
        fs.sync().await.unwrap();
        let r = fs.check().await.unwrap();
        assert!(r.problems.is_empty(), "{:?}", r.problems);
        let d = fs.unmount().await.unwrap();
        fsck_clean(&d, "dirs");
    })
}

/// Block `i` of `ino` must hold `pattern(i + base)`, for the first `blocks` blocks.
async fn check_blocks(fs: &mut Ext4<MemDisk>, ino: Ino, blocks: u32, base: u64) {
    let mut buf = vec![0u8; 4096];
    for i in 0..blocks {
        fs.read_at(ino, i as u64 * 4096, &mut buf).await.unwrap();
        assert!(buf == pattern(i as u64 + base, 4096), "block {}", i);
    }
}

#[test]
fn fragmented_files_and_truncate() {
    block_on(async {
        let mut fs = mount(fresh(300, 4).await).await;
        let a = fs.create("/a").await.unwrap();
        let b = fs.create("/b").await.unwrap();
        // Alternating single blocks: every block of each file is its own extent, so the trees
        // grow two levels deep (4 in the inode, 340 a block).
        let n = 1500u32;
        for i in 0..n {
            fs.write_at(a, i as u64 * 4096, &pattern(i as u64, 4096)).await.unwrap();
            fs.write_at(b, i as u64 * 4096, &pattern(i as u64 + 100_000, 4096)).await.unwrap();
        }
        check_blocks(&mut fs, a, n, 0).await;
        fs.sync().await.unwrap();
        fsck_clean(&fs.device().clone(), "frag-full");
        fs.set_len(a, 700 * 4096 + 123).await.unwrap();
        check_blocks(&mut fs, a, 700, 0).await;
        let mut buf = vec![0u8; 4096];
        assert_eq!(fs.read_at(a, 700 * 4096, &mut buf).await.unwrap(), 123);
        assert!(buf[..123] == pattern(700, 4096)[..123]);
        // Growing leaves zeros, also in the rest of the cut block.
        fs.set_len(a, 800 * 4096).await.unwrap();
        assert_eq!(fs.read_at(a, 700 * 4096, &mut buf).await.unwrap(), 4096);
        assert!(buf[..123] == pattern(700, 4096)[..123] && buf[123..].iter().all(|&x| x == 0));
        assert_eq!(fs.read_at(a, 750 * 4096, &mut buf).await.unwrap(), 4096);
        assert!(buf.iter().all(|&x| x == 0));
        fs.write_at(a, 790 * 4096 + 5, b"hole then data").await.unwrap();
        check_blocks(&mut fs, b, n, 100_000).await;
        fs.set_len(b, 0).await.unwrap();
        fs.remove("/a").await.unwrap();
        let r = fs.check().await.unwrap();
        assert!(r.problems.is_empty(), "{:?}", r.problems);
        let d = fs.unmount().await.unwrap();
        fsck_clean(&d, "frag-truncated");
    })
}

#[test]
fn full_device() {
    block_on(async {
        let mut fs = mount(fresh(140, 5).await).await;
        let ino = fs.create("/big").await.unwrap();
        let chunk = pattern(9, 1 << 20);
        let mut total = 0u64;
        loop {
            let n = fs.write_at(ino, total, &chunk).await;
            match n {
                Ok(0) | Err(Error::NoSpace) => break,
                Ok(n) => total += n as u64,
                Err(e) => panic!("{:?}", e),
            }
        }
        assert!(total > 100 << 20);
        // Small files still fit in the metadata reserve? No: data cannot use it.
        let small = fs.create("/small").await.unwrap();
        assert_eq!(fs.write_at(small, 0, b"x").await, Err(Error::NoSpace));
        fs.sync().await.unwrap();
        fsck_clean(&fs.device().clone(), "full");
        fs.remove("/big").await.unwrap();
        assert_eq!(fs.write_at(small, 0, b"x").await.unwrap(), 1);
        let d = fs.unmount().await.unwrap();
        fsck_clean(&d, "full-freed");
    })
}

#[test]
fn rejects_bad_names() {
    block_on(async {
        let mut fs = mount(fresh(140, 6).await).await;
        for bad in ["/", "/.", "/..", "/a/..", "/x\0y"] {
            assert!(fs.create(bad).await.is_err(), "{:?}", bad);
        }
        let long = "/".to_string() + &"n".repeat(256);
        assert_eq!(fs.create(&long).await, Err(Error::BadName));
        let ok = "/".to_string() + &"n".repeat(255);
        fs.create(&ok).await.unwrap();
        let d = fs.unmount().await.unwrap();
        fsck_clean(&d, "names");
    })
}

#[test]
fn check_finds_damage() {
    block_on(async {
        let mut fs = mount(fresh(140, 7).await).await;
        fs.mkdir("/d").await.unwrap();
        for i in 0..30 {
            let ino = fs.create(&format!("/d/f{}", i)).await.unwrap();
            fs.write_at(ino, 0, &pattern(i, 20_000 + i as usize * 5000)).await.unwrap();
        }
        fs.remove("/d/f3").await.unwrap();
        let r = fs.check().await.unwrap();
        assert!(r.problems.is_empty(), "{:?}", r.problems);
        assert_eq!((r.dirs, r.files), (3, 29));
        let mut d = fs.unmount().await.unwrap();
        // A block marked free behind the file system's back: block bitmap of group 0 is block 1 +
        // the descriptor table (one block) = 2; clear a bit in the data area.
        let mut map = vec![0u8; BLOCK_SIZE];
        d.read(2, &mut map).await.unwrap();
        let byte = (0..map.len()).rev().find(|&i| map[i] == 0xFF && i < 4000).unwrap();
        map[byte] &= !1;
        d.write(2, &map).await.unwrap();
        // The bitmap checksum is now wrong too: check what mount says, then let check report.
        match Ext4::mount(d, MountOptions::default()).await {
            Ok(mut fs) => {
                let r = fs.check().await.unwrap();
                assert!(!r.problems.is_empty());
                println!("{:?}", r.problems);
            }
            Err(e) => println!("mount refused: {:?}", e),
        }
    })
}

#[test]
fn room_ahead() {
    block_on(async {
        let mut fs = mount(fresh(140, 12).await).await;
        let ino = fs.create("/f").await.unwrap();
        // Data with holes around it.
        let data = pattern(3, 10_000);
        fs.write_at(ino, 50_000, &data).await.unwrap();
        let free = fs.stats().free_blocks;
        let (offset, len) = (5000u64, 300_000u64);
        let (mut at, mut calls) = (offset, 0);
        while at < offset + len {
            let next = fs.allocate(ino, at, offset + len - at, 64 << 10).await.unwrap();
            assert!(next > at && next - at <= 64 << 10);
            at = next;
            calls += 1;
        }
        assert!(at == offset + len && calls >= 5);
        assert_eq!(fs.metadata(ino).await.unwrap().size, offset + len);
        let mut wanted = vec![0; (offset + len) as usize];
        wanted[50_000..60_000].copy_from_slice(&data);
        let mut back = vec![1; wanted.len()];
        fs.read_at(ino, 0, &mut back).await.unwrap();
        assert!(back == wanted);
        // Blocks 1 to 74, of which 12 to 14 were there.
        assert_eq!(free - fs.stats().free_blocks, 71);
        // Once more, and inside: nothing to do, and the file does not shrink.
        assert_eq!(fs.allocate(ino, 5000, 100, 1 << 20).await, Ok(5100));
        assert_eq!((free - fs.stats().free_blocks, fs.metadata(ino).await.unwrap().size), (71, offset + len));
        // More than there is: refused before anything is changed.
        let free = fs.stats().free_blocks;
        assert_eq!(fs.allocate(ino, 0, 1 << 30, 1 << 20).await, Err(Error::NoSpace));
        assert_eq!((fs.stats().free_blocks, fs.metadata(ino).await.unwrap().size), (free, offset + len));
        // What was given can be written when the device is full.
        let big = fs.create("/big").await.unwrap();
        let chunk = pattern(9, 1 << 20);
        let mut total = 0;
        while let Ok(n @ 1..) = fs.write_at(big, total, &chunk).await {
            total += n as u64;
        }
        assert_eq!(fs.write_at(big, total + 4096, b"x").await, Err(Error::NoSpace));
        assert_eq!(fs.write_at(ino, 100_000, &chunk[..200_000]).await, Ok(200_000));
        let d = fs.unmount().await.unwrap();
        fsck_clean(&d, "ahead");
    })
}
