//! Files that are removed while in use, and modes, owners and times.

mod common;

use common::*;
use ext4_rs::*;

async fn blank(uuid: u8) -> MemDisk {
    let mut d = MemDisk::new(140);
    format(&mut d, &FormatOptions { uuid: [uuid; 16], inodes_per_group: 512, journal_blocks: 1024, ..Default::default() }).await.unwrap();
    d
}

async fn mount(d: MemDisk) -> Ext4<MemDisk> {
    Ext4::mount(d, MountOptions::default()).await.unwrap()
}

async fn sound(fs: &mut Ext4<MemDisk>) -> CheckReport {
    let r = fs.check().await.unwrap();
    assert!(r.problems.is_empty(), "{:?}", r.problems);
    r
}

fn counts(fs: &Ext4<MemDisk>) -> (u64, u32) {
    (fs.stats().free_blocks, fs.stats().free_inodes)
}

#[test]
fn a_held_file_outlives_its_names() {
    block_on(async {
        let mut fs = mount(blank(31).await).await;
        let free = counts(&fs);
        let data = pattern(1, 100_000);
        let mut inos = Vec::new();
        for name in ["/a", "/b", "/c"] {
            let ino = fs.create(name).await.unwrap();
            fs.write_at(ino, 0, &data).await.unwrap();
            fs.hold(ino);
            fs.remove(name).await.unwrap();
            assert_eq!(fs.lookup(name).await.unwrap(), None);
            inos.push(ino);
        }
        fs.hold(inos[1]);
        assert_eq!(fs.removed_but_held().len(), 3);
        // Read, written and cut as before.
        let mut back = vec![0; data.len()];
        for &ino in &inos {
            assert_eq!(fs.read_at(ino, 0, &mut back).await.unwrap(), data.len());
            assert!(back == data);
            assert_eq!(fs.metadata(ino).await.unwrap().links, 0);
        }
        fs.write_at(inos[0], 200_000, b"more").await.unwrap();
        fs.set_len(inos[2], 10).await.unwrap();
        assert_eq!(sound(&mut fs).await.held, 3);
        // From the middle of the list, held twice; then its ends.
        fs.let_go(inos[1]).await.unwrap();
        assert_eq!(fs.removed_but_held().len(), 3);
        fs.let_go(inos[1]).await.unwrap();
        assert_eq!(fs.read_at(inos[1], 0, &mut back).await, Err(Error::NotFound));
        assert_eq!(fs.write_at(inos[1], 0, b"x").await, Err(Error::NotFound));
        assert_eq!(fs.metadata(inos[1]).await, Err(Error::NotFound));
        assert_eq!(sound(&mut fs).await.held, 2);
        fs.let_go(inos[2]).await.unwrap();
        fs.let_go(inos[0]).await.unwrap();
        assert_eq!(sound(&mut fs).await.held, 0);
        assert_eq!(counts(&fs), free);

        // Replaced by a rename; a directory; a second name; let go with its name still there.
        let old = fs.create("/old").await.unwrap();
        fs.write_at(old, 0, b"old").await.unwrap();
        fs.hold(old);
        fs.create("/new").await.unwrap();
        fs.rename("/new", "/old").await.unwrap();
        assert_eq!(fs.read_at(old, 0, &mut back).await.unwrap(), 3);
        let dir = fs.mkdir("/dir").await.unwrap();
        fs.hold(dir);
        fs.remove("/dir").await.unwrap();
        fs.read_dir(dir, |_| panic!("an entry")).await.unwrap();
        let two = fs.create("/one").await.unwrap();
        fs.hold(two);
        fs.hard_link("/one", "/two").await.unwrap();
        fs.remove("/one").await.unwrap();
        fs.let_go(two).await.unwrap();
        assert_eq!(fs.lookup("/two").await.unwrap(), Some(two));
        assert_eq!(sound(&mut fs).await.held, 2);
        // Unmounting frees what is left.
        let d = fs.unmount().await.unwrap();
        fsck_clean(&d, "held-unmounted");
        let mut fs = mount(d).await;
        fs.remove("/old").await.unwrap();
        fs.remove("/two").await.unwrap();
        assert_eq!(counts(&fs), free);
    })
}

/// The power goes at every write while files are removed, held and let go: this crate and
/// e2fsck both find a sound file system, and nothing of what had no name is left.
#[test]
fn a_power_cut_frees_what_was_held() {
    block_on(async {
        let base = blank(32).await;
        let mut fs = mount(base.clone()).await;
        let free = counts(&fs);
        fs.device().log = Some(Vec::new());
        let mut inos = Vec::new();
        for n in 0..4u64 {
            let name = format!("/f{}", n);
            let ino = fs.create(&name).await.unwrap();
            fs.write_at(ino, 0, &pattern(n, 60_000)).await.unwrap();
            fs.hold(ino);
            inos.push(ino);
        }
        fs.sync().await.unwrap();
        for n in 0..4 {
            fs.remove(&format!("/f{}", n)).await.unwrap();
            fs.sync().await.unwrap();
        }
        fs.write_at(inos[1], 60_000, &pattern(9, 9000)).await.unwrap();
        fs.sync().await.unwrap();
        for n in [2, 0] {
            fs.let_go(inos[n]).await.unwrap();
            fs.sync().await.unwrap();
        }
        let log = fs.device().log.take().unwrap();
        let base = {
            // What the mount itself wrote is not in the log.
            let mut fs = mount(base).await;
            fs.device().clone()
        };
        let mut most = 0;
        for n in 0..=log.len() {
            let cut = MemDisk::replay_log(&base, &log, n);
            if n % 7 == 0 || n == log.len() {
                fsck_repair(&cut, "held-cut");
            }
            let mut fs = mount(cut).await;
            let r = sound(&mut fs).await;
            assert_eq!(r.held, 0);
            most = most.max(r.files);
            if r.files == 0 {
                assert_eq!(counts(&fs), free, "after {} events", n);
            }
            let d = fs.unmount().await.unwrap();
            if n % 7 == 3 {
                fsck_clean(&d, "held-cut-mounted");
            }
        }
        assert_eq!(most, 4);
    })
}

#[test]
fn modes_owners_and_times() {
    block_on(async {
        let mut fs = mount(blank(33).await).await;
        let file = fs.create_with("/key", 0o600).await.unwrap();
        let dir = fs.mkdir_with("/private", 0o700).await.unwrap();
        let plain = fs.create("/plain").await.unwrap();
        let mut modes = Vec::new();
        for ino in [file, dir, plain] {
            modes.push(fs.metadata(ino).await.unwrap().mode);
        }
        assert_eq!(modes, [0o600, 0o700, 0o644]);
        let (accessed, modified) = (Time { seconds: 1_000_000_000, nanos: 5 }, Time { seconds: 5_000_000_000, nanos: 123_456_789 });
        fs.device().now += 10;
        let now = fs.device().time();
        let changes = Changes { mode: Some(0o4755), uid: Some(70_000), gid: Some(7), accessed: Some(accessed), modified: Some(modified) };
        fs.change(file, &changes).await.unwrap();
        fs.change(dir, &Changes { gid: Some(100_000), ..Default::default() }).await.unwrap();
        let d = fs.unmount().await.unwrap();
        fsck_clean(&d, "attributes");
        if have_e2fsprogs() {
            let (_, text) = wsl_sh(&d.save("attributes"), "/usr/sbin/debugfs -R 'stat /key' \"$IMG\"");
            for part in ["Mode:  04755", "User: 70000", "Group:     7", "Type: regular", "0x3b9aca00:00000014"] {
                assert!(text.contains(part), "no {:?} in {}", part, text);
            }
        }
        let mut fs = mount(d).await;
        let m = fs.metadata(file).await.unwrap();
        assert_eq!((m.kind, m.mode, m.uid, m.gid), (Kind::File, 0o4755, 70_000, 7));
        assert_eq!((m.accessed, m.modified, m.changed), (accessed, modified, now));
        let m = fs.metadata(dir).await.unwrap();
        assert_eq!((m.kind, m.mode, m.uid, m.gid), (Kind::Dir, 0o700, 0, 100_000));
        // Writing sets the time of the last change; the mode stays.
        fs.write_at(file, 0, b"x").await.unwrap();
        let m = fs.metadata(file).await.unwrap();
        assert_eq!((m.modified, m.mode), (fs.device().time(), 0o4755));
        fs.remove("/key").await.unwrap();
        assert_eq!(fs.change(file, &changes).await, Err(Error::NotFound));
        sound(&mut fs).await;
    })
}

#[test]
fn names_of_sockets() {
    block_on(async {
        let mut fs = mount(blank(34).await).await;
        let ino = fs.make_socket("/log", 0o666).await.unwrap();
        assert_eq!(fs.make_socket("/log", 0o666).await, Err(Error::Exists));
        fs.make_socket("/gone", 0o600).await.unwrap();
        fs.remove("/gone").await.unwrap();
        let m = fs.metadata(ino).await.unwrap();
        assert_eq!((m.kind, m.format, m.mode, m.size, m.links), (Kind::Other, 0o140000, 0o666, 0, 1));
        assert!(fs.read_at(ino, 0, &mut [0; 8]).await.is_err());
        assert!(fs.write_at(ino, 0, b"x").await.is_err());
        fs.rename("/log", "/log2").await.unwrap();
        let file = fs.create("/file").await.unwrap();
        assert_eq!(fs.metadata(file).await.unwrap().format, 0o100000);
        sound(&mut fs).await;
        let d = fs.unmount().await.unwrap();
        fsck_clean(&d, "sockets");
        if have_e2fsprogs() {
            let (_, text) = wsl_sh(&d.save("sockets"), "/usr/sbin/debugfs -R 'stat /log2' \"$IMG\"");
            assert!(text.contains("Type: socket") && text.contains("Mode:  0666"), "{}", text);
        }
        let mut fs = mount(d).await;
        assert_eq!(fs.lookup("/log2").await.unwrap(), Some(ino));
        fs.remove("/log2").await.unwrap();
        sound(&mut fs).await;
    })
}

#[test]
fn names_of_pipes() {
    block_on(async {
        let mut fs = mount(blank(35).await).await;
        let ino = fs.make_fifo("/pipe", 0o620).await.unwrap();
        assert_eq!(fs.make_fifo("/pipe", 0o620).await, Err(Error::Exists));
        let m = fs.metadata(ino).await.unwrap();
        assert_eq!((m.kind, m.format, m.mode, m.size, m.links), (Kind::Other, 0o010000, 0o620, 0, 1));
        assert!(fs.write_at(ino, 0, b"x").await.is_err());
        assert!(fs.allocate(ino, 0, 1, 1).await.is_err());
        fs.hard_link("/pipe", "/same").await.unwrap();
        sound(&mut fs).await;
        let d = fs.unmount().await.unwrap();
        fsck_clean(&d, "pipes");
        if have_e2fsprogs() {
            let (_, text) = wsl_sh(&d.save("pipes"), "/usr/sbin/debugfs -R 'stat /same' \"$IMG\"");
            assert!(text.contains("Type: FIFO") && text.contains("Mode:  0620"), "{}", text);
        }
    })
}
