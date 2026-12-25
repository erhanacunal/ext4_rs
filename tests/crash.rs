//! Power loss at every point of a run of transactions: the disk as it was after the first
//! `n` writes must mount (replaying the journal), hold exactly the files of the last or the
//! next synced state, and pass `e2fsck`; `e2fsck -fy` (Linux's replay) must agree.

mod common;

use std::collections::BTreeMap;
use std::future::Future;
use std::task::{Context, Poll, Waker};

use common::*;
use ext4_rs::*;

type State = BTreeMap<String, Vec<u8>>;

async fn snapshot(fs: &mut Ext4<MemDisk>) -> State {
    async fn walk(fs: &mut Ext4<MemDisk>, dir: Ino, path: &str, out: &mut State) {
        let mut entries = Vec::new();
        fs.read_dir(dir, |e| {
            entries.push((String::from_utf8(e.name.to_vec()).unwrap(), e.ino, e.kind));
            true
        }).await
        .unwrap();
        for (name, ino, kind) in entries {
            let p = format!("{}/{}", path, name);
            match kind {
                Kind::Dir => {
                    out.insert(p.clone() + "/", Vec::new());
                    Box::pin(walk(fs, ino, &p, out)).await;
                }
                Kind::Symlink => {
                    let links = fs.metadata(ino).await.unwrap().links;
                    out.insert(format!("{} ({} links) ->", p, links), fs.read_link(ino).await.unwrap());
                }
                _ => {
                    let meta = fs.metadata(ino).await.unwrap();
                    let mut data = vec![0u8; meta.size as usize];
                    fs.read_at(ino, 0, &mut data).await.unwrap();
                    out.insert(if meta.links == 1 { p } else { format!("{} ({} links)", p, meta.links) }, data);
                }
            }
        }
    }
    let mut out = State::new();
    walk(fs, ROOT_INO, "", &mut out).await;
    out
}

/// The workload: each step is one transaction (synced at its end).
async fn step(fs: &mut Ext4<MemDisk>, i: usize) {
    match i {
        0 => {
            fs.mkdir("/data").await.unwrap();
            for k in 0..20 {
                let ino = fs.create(&format!("/data/f{}", k)).await.unwrap();
                fs.write_at(ino, 0, &pattern(k, 1000 + k as usize * 3000)).await.unwrap();
            }
        }
        1 => {
            // The safe way to replace a file: write a new one, rename it over the old.
            let ino = fs.create("/data/f3.new").await.unwrap();
            fs.write_at(ino, 0, &pattern(333, 70_000)).await.unwrap();
            fs.rename("/data/f3.new", "/data/f3").await.unwrap();
            for k in (0..20).step_by(3) {
                if k != 3 {
                    fs.remove(&format!("/data/f{}", k)).await.unwrap();
                }
            }
            fs.mkdir("/data/sub").await.unwrap();
            fs.rename("/data/f1", "/data/sub/one").await.unwrap();
        }
        2 => {
            let ino = fs.create("/big").await.unwrap();
            fs.write_at(ino, 0, &pattern(77, 3 << 20)).await.unwrap();
            fs.remove("/data/f2").await.unwrap();
            for k in 0..100 {
                fs.create(&format!("/data/sub/empty-{}", k)).await.unwrap();
            }
        }
        3 => {
            fs.hard_link("/big", "/data/big2").await.unwrap();
            fs.hard_link("/data/f4", "/f4").await.unwrap();
            fs.symlink("../big", "/data/short").await.unwrap();
            fs.symlink(&"long/".repeat(500), "/data/long").await.unwrap();
            fs.symlink(&"other/".repeat(20), "/long2").await.unwrap();
        }
        4 => {
            // Each way a link goes: a name of several, the last one, a replaced one.
            fs.remove("/big").await.unwrap();
            fs.remove("/data/f4").await.unwrap();
            fs.remove("/f4").await.unwrap();
            fs.remove("/data/long").await.unwrap();
            fs.rename("/data/short", "/long2").await.unwrap();
            fs.symlink(&"again/".repeat(100), "/data/long").await.unwrap();
        }
        _ => unreachable!(),
    }
    fs.sync().await.unwrap();
}

const STEPS: usize = 5;

#[test]
fn power_loss_anywhere() {
    block_on(async {
        let mut base = MemDisk::new(150);
        format(&mut base, &FormatOptions { uuid: [7; 16], inodes_per_group: 512, journal_blocks: 1024, ..Default::default() }).await.unwrap();

        // The states after each step, and the write log of the run.
        let mut states = Vec::new();
        let mut disk = base.clone();
        disk.log = Some(Vec::new());
        let mut fs = Ext4::mount(disk, MountOptions::default()).await.unwrap();
        states.push(snapshot(&mut fs).await);
        // Where each step's sync ended in the log.
        let mut ends = Vec::new();
        for i in 0..STEPS {
            step(&mut fs, i).await;
            states.push(snapshot(&mut fs).await);
            ends.push(fs.device().log.as_ref().unwrap().len());
        }
        let log = fs.device().log.clone().unwrap();
        println!("{} events, steps end at {:?}", log.len(), ends);

        // Every event boundary is a cut point; e2fsck's own replay runs on a sample.
        let mut checked_by_e2fsck = 0;
        for n in 0..=log.len() {
            let crashed = MemDisk::replay_log(&base, &log, n);
            // The step this cut falls in: state `k` or `k + 1` is acceptable.
            let k = ends.iter().position(|&e| n < e).unwrap_or(STEPS);
            let mut fs = Ext4::mount(crashed.clone(), MountOptions::default()).await.unwrap_or_else(|e| panic!("cut {}: {:?}", n, e));
            let now = snapshot(&mut fs).await;
            let ok = now == states[k] || (k < STEPS && now == states[k + 1]);
            assert!(ok, "cut {}: state matches neither step {} nor {}", n, k, k + 1);
            assert!(fs.mount_state().0 || n == 0, "cut {}: mount saw a clean file system", n);
            let report = fs.check().await.unwrap();
            assert!(report.problems.is_empty(), "cut {}: {:?}", n, report.problems);
            let after = fs.unmount().await.unwrap();
            if have_e2fsprogs() && (n % 7 == 0 || ends.contains(&n) || n == log.len()) {
                fsck_clean(&after, "crash-ours");
                let repaired = fsck_repair(&crashed, "crash-linux");
                let mut fs = Ext4::mount(repaired, MountOptions::default()).await.unwrap();
                let linux = snapshot(&mut fs).await;
                assert!(linux == now, "cut {}: e2fsck's replay differs from ours", n);
                checked_by_e2fsck += 1;
            }
        }
        println!("{} cuts checked with e2fsck", checked_by_e2fsck);

        // Writes between two flushes may land in any order: everything up to a flush, then only
        // one of the writes after it.
        let mut reordered = 0;
        let mut last_flush = 0;
        for (i, e) in log.iter().enumerate() {
            match e {
                Event::Flush => last_flush = i + 1,
                Event::Write(..) if i > last_flush => {
                    let mut events: Vec<Event> = log[..last_flush].to_vec();
                    events.push(e.clone());
                    let crashed = MemDisk::replay_log(&base, &events, events.len());
                    let k = ends.iter().position(|&end| last_flush < end).unwrap_or(STEPS);
                    let mut fs = Ext4::mount(crashed, MountOptions::default()).await.unwrap_or_else(|e| panic!("write {} alone: {:?}", i, e));
                    let now = snapshot(&mut fs).await;
                    assert!(now == states[k] || (k < STEPS && now == states[k + 1]), "write {} alone", i);
                    let report = fs.check().await.unwrap();
                    assert!(report.problems.is_empty(), "write {} alone: {:?}", i, report.problems);
                    let after = fs.unmount().await.unwrap();
                    if have_e2fsprogs() && reordered % 5 == 0 {
                        fsck_clean(&after, "crash-reordered");
                    }
                    reordered += 1;
                }
                _ => {}
            }
        }
        println!("{} reordered cuts", reordered);
    })
}

#[test]
fn failed_write_makes_it_read_only() {
    block_on(async {
        let mut base = MemDisk::new(150);
        format(&mut base, &FormatOptions { uuid: [8; 16], inodes_per_group: 512, journal_blocks: 1024, ..Default::default() }).await.unwrap();
        let mut fs = Ext4::mount(base, MountOptions::default()).await.unwrap();
        fs.mkdir("/kept").await.unwrap();
        fs.sync().await.unwrap();
        let before = snapshot(&mut fs).await;
        let synced = fs.device().clone();
        // The device fails after `n` more writes, at each point of the commit: before the commit
        // block is written the change is gone, after it the replay finishes it.
        let mut outcomes = Vec::new();
        for n in 0..8 {
            let mut fs = Ext4::mount(synced.clone(), MountOptions::default()).await.unwrap();
            fs.mkdir("/new").await.unwrap();
            fs.device().fail_after = Some(n);
            let result = fs.sync().await;
            if result.is_err() {
                assert_eq!(result, Err(Error::Io));
                assert_eq!(fs.create("/x").await, Err(Error::ReadOnly));
            }
            let mut disk = fs.device().clone();
            disk.fail_after = None;
            let mut fs = Ext4::mount(disk, MountOptions::default()).await.unwrap();
            let now = snapshot(&mut fs).await;
            let has_new = now.contains_key("/new/");
            let mut without = now.clone();
            without.remove("/new/");
            assert_eq!(without, before, "fail after {}", n);
            outcomes.push((n, result.is_ok(), has_new));
            let d = fs.unmount().await.unwrap();
            fsck_clean(&d, "failed-write");
        }
        println!("{:?}", outcomes);
        // Failing at the first write (the log) loses the change; no failure keeps it.
        assert_eq!(outcomes[0], (0, false, false));
        assert!(outcomes.last().unwrap().1 && outcomes.last().unwrap().2);
    })
}

#[test]
fn commit_to_log_only_replays() {
    block_on(async {
        let mut base = MemDisk::new(150);
        format(&mut base, &FormatOptions { uuid: [9; 16], inodes_per_group: 512, journal_blocks: 1024, ..Default::default() }).await.unwrap();
        let mut fs = Ext4::mount(base, MountOptions::default()).await.unwrap();
        let ino = fs.create("/cut").await.unwrap();
        fs.write_at(ino, 0, &pattern(5, 50_000)).await.unwrap();
        fs.commit_to_log_only().await.unwrap();
        assert_eq!(fs.create("/x").await, Err(Error::ReadOnly));
        let disk = fs.device().clone();
        let mut fs = Ext4::mount(disk, MountOptions::default()).await.unwrap();
        assert_eq!(fs.mount_state(), (true, true));
        let ino = fs.lookup("/cut").await.unwrap().unwrap();
        let mut back = vec![0u8; 50_000];
        assert_eq!(fs.read_at(ino, 0, &mut back).await.unwrap(), 50_000);
        assert!(back == pattern(5, 50_000));
        assert!(fs.check().await.unwrap().problems.is_empty());
        let d = fs.unmount().await.unwrap();
        fsck_clean(&d, "log-only");
    })
}

/// A change whose future is dropped part way (after each number of polls) must never commit:
/// the file system turns read-only, and a remount sees the state before it.
#[test]
fn cancelled_change_never_commits() {
    block_on(async {
        let mut base = MemDisk::new(150);
        format(&mut base, &FormatOptions { uuid: [10; 16], inodes_per_group: 512, journal_blocks: 1024, ..Default::default() })
            .await
            .unwrap();
        let mut fs = Ext4::mount(base, MountOptions::default()).await.unwrap();
        fs.mkdir("/kept").await.unwrap();
        let ino = fs.create("/kept/f").await.unwrap();
        fs.write_at(ino, 0, &pattern(1, 30_000)).await.unwrap();
        fs.sync().await.unwrap();
        let before = snapshot(&mut fs).await;
        let synced = fs.unmount().await.unwrap();

        let mut cx = Context::from_waker(Waker::noop());
        let mut cancelled = 0;
        for polls in 1.. {
            let mut fs = Ext4::mount(synced.clone(), MountOptions::default()).await.unwrap();
            let done = {
                // Changes the transaction in several places: a new directory, a file in it,
                // data, links, and a rename over an existing file.
                let mut op = Box::pin(async {
                    fs.mkdir("/new").await?;
                    let ino = fs.create("/new/g").await?;
                    fs.write_at(ino, 0, &pattern(2, 50_000)).await?;
                    fs.symlink(&"long/".repeat(50), "/new/long").await?;
                    fs.symlink("g", "/new/short").await?;
                    fs.hard_link("/kept/f", "/new/f").await?;
                    fs.rename("/new/g", "/kept/f").await
                });
                (0..polls).any(|_| matches!(op.as_mut().poll(&mut cx), Poll::Ready(_)))
            };
            if done {
                break;
            }
            cancelled += 1;
            assert_eq!(fs.create("/x").await, Err(Error::ReadOnly), "after {} polls", polls);
            // Reads still work, and see the last commit.
            assert!(snapshot(&mut fs).await == before, "after {} polls", polls);
            let disk = fs.device().clone();
            let mut fs = Ext4::mount(disk, MountOptions::default()).await.unwrap();
            assert!(snapshot(&mut fs).await == before, "remounted after {} polls", polls);
            let report = fs.check().await.unwrap();
            assert!(report.problems.is_empty(), "after {} polls: {:?}", polls, report.problems);
        }
        assert!(cancelled >= 5, "only {} cut points", cancelled);
        println!("{} cut points", cancelled);
    })
}
