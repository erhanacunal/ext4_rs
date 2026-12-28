//! The mounted file system and its operations.

use alloc::borrow::Cow;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use alloc::vec::Vec;

use crate::alloc_bits::META_RESERVE;
use crate::cache::Cache;
use crate::dir::{self, FT_DIR, FT_FIFO, FT_REG, FT_SOCK, FT_SYMLINK};
use crate::extent::Mapping;
use crate::inode::{I_BLOCK, INDEX_FL, Inode, S_IFDIR, S_IFIFO, S_IFLNK, S_IFMT, S_IFREG, S_IFSOCK};
use crate::journal::Journal;
use crate::layout::*;
use crate::{BLOCK_SIZE, BlockDevice, Error, ROOT_INO, Result, Time};

/// An inode number.
pub type Ino = u32;

/// What an inode is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    /// A symbolic link (see [`Ext4::read_link`]).
    Symlink,
    /// Anything else, such as the name of a socket ([`Ext4::make_socket`]) or a pipe: see [`Metadata::format`].
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Metadata {
    pub kind: Kind,
    /// Bytes in a file; of a symbolic link, the length of its target.
    pub size: u64,
    /// Names a file has (hard links); a directory has 2 and one for each subdirectory. 0: it was
    /// removed, but is held (see [`Ext4::hold`]).
    pub links: u32,
    /// The last change of the contents: seconds since 1970.
    pub mtime: u32,
    /// The bits of the mode that say what it is: `S_IFREG` (0o100000), `S_IFSOCK` (0o140000), ...
    pub format: u16,
    /// The permission bits (the low 12 of the mode). They are kept, not enforced.
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    /// The last change of the contents (`mtime`, more exactly).
    pub modified: Time,
    /// The last change of the contents or of what is known of the file.
    pub changed: Time,
    /// When it was made, or what [`Ext4::change`] set: reading does not set it.
    pub accessed: Time,
}

/// What [`Ext4::change`] sets; `None` stays as it is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    /// The permission bits (the low 12).
    pub mode: Option<u16>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub accessed: Option<Time>,
    pub modified: Option<Time>,
}

/// One entry [`Ext4::read_dir`] hands out (`.` and `..` left out).
pub struct DirEntry<'a> {
    pub name: &'a [u8],
    pub ino: Ino,
    pub kind: Kind,
    /// Where it is in the directory: greater than those before it, and the same as long as the
    /// entry is there. From `place + 1` on [`Ext4::read_dir_from`] hands out what follows it.
    pub place: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Stats {
    pub blocks: u64,
    pub free_blocks: u64,
    pub inodes: u32,
    pub free_inodes: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct MountOptions {
    /// Clean metadata blocks the cache keeps (4 KiB each).
    pub cache_blocks: usize,
    /// A transaction commits by itself once it holds this many blocks (4 KiB each, kept in
    /// memory until then). Capped by the journal's size.
    pub commit_blocks: usize,
}

impl Default for MountOptions {
    fn default() -> Self {
        Self { cache_blocks: 1024, commit_blocks: 1024 }
    }
}

/// Data blocks one step of [`Ext4::write_at`] allocates or writes (a transaction may commit
/// between steps).
const WRITE_STEP: u32 = 1024;
/// Blocks [`Ext4::allocate`] fills with zeros at once.
const ZERO_STEP: u32 = 32;

/// Symbolic links one path may lead through (Linux's `MAXSYMLINKS`).
const MAX_FOLLOW: usize = 40;

pub struct Ext4<D: BlockDevice> {
    pub(crate) dev: D,
    pub(crate) cache: Cache,
    pub(crate) sb: Superblock,
    pub(crate) sb_dirty: bool,
    pub(crate) geo: Geometry,
    pub(crate) groups: Vec<GroupDesc>,
    /// Groups whose descriptor or bitmaps changed in the running transaction.
    pub(crate) dirty_groups: BTreeSet<u32>,
    pub(crate) seed: u32,
    pub(crate) journal: Journal,
    /// Blocks freed in the running transaction (start → length): not given out again until
    /// it commits, so a crash before then cannot leave a file pointing at reused blocks.
    pub(crate) freed: BTreeMap<u64, u32>,
    /// A write failed: no more changes (the journal keeps the device consistent).
    pub(crate) failed: bool,
    /// [`Cache::changes`] when the last commit finished.
    pub(crate) committed_at: u64,
    pub(crate) commit_blocks: usize,
    pub(crate) generation: u32,
    /// Inodes in use, and how often: their last name's removal does not free them.
    pub(crate) held: BTreeMap<Ino, u32>,
    /// Inodes without names that were held, in the order of the list on the device.
    pub(crate) orphans: Vec<Ino>,
    /// Whether mount found the file system not cleanly unmounted, and replayed a transaction.
    pub(crate) unclean: bool,
    pub(crate) replayed: bool,
    /// A change or a commit is under way. Still set when the next operation starts, it means
    /// that one's future was dropped part way (see [`Self::recover_cancelled`]).
    pub(crate) busy: bool,
}

/// Checks one path component.
fn check_name(name: &[u8]) -> Result<()> {
    if name.is_empty() || name.len() > 255 || name == b"." || name == b".." || name.contains(&0) || name.contains(&b'/') {
        return Err(Error::BadName);
    }
    Ok(())
}

fn components(path: &str) -> impl Iterator<Item = &[u8]> {
    path.split('/').filter(|c| !c.is_empty()).map(str::as_bytes)
}

impl<D: BlockDevice> Ext4<D> {
    /// Mounts the file system on `dev`, replaying a committed transaction a power loss left
    /// in the journal.
    pub async fn mount(mut dev: D, options: MountOptions) -> Result<Self> {
        let mut block0 = vec![0u8; BLOCK_SIZE];
        dev.read(0, &mut block0).await?;
        let mut sb = Superblock { raw: block0[SB_OFFSET..SB_OFFSET + SB_SIZE].try_into().unwrap() };
        let geo = sb.check(dev.blocks())?;
        let seed = sb.csum_seed();
        let mut cache = Cache::new(options.cache_blocks);

        // The journal, before anything else is read: a replay may rewrite any block.
        let journal_inode = read_inode_raw(&mut dev, &mut cache, &geo, seed, JOURNAL_INO).await?;
        let unclean = sb.u32(sb::FEATURE_INCOMPAT) & INCOMPAT_RECOVER != 0;
        let mut journal = Journal::open(&mut dev, &journal_inode, &sb.uuid()).await?;
        let replayed = journal.replay(&mut dev).await?;
        if replayed {
            cache.clear();
            dev.read(0, &mut block0).await?;
            sb = Superblock { raw: block0[SB_OFFSET..SB_OFFSET + SB_SIZE].try_into().unwrap() };
            sb.check(dev.blocks())?;
        }

        let mut groups = Vec::with_capacity(geo.groups as usize);
        for g in 0..geo.groups {
            let block = cache.get(&mut dev, 1 + (g / DESCS_PER_BLOCK) as u64).await?;
            let at = (g % DESCS_PER_BLOCK) as usize * DESC_SIZE;
            let desc = GroupDesc { raw: block[at..at + DESC_SIZE].try_into().unwrap() };
            if desc.u16(gd::CHECKSUM) != desc.checksum(seed, g) {
                return Err(Error::Corrupt("group descriptor checksum"));
            }
            let bb = geo.block_bitmap(g);
            if desc.u32(gd::BLOCK_BITMAP) as u64 != bb
                || desc.u32(gd::INODE_BITMAP) as u64 != bb + 1
                || desc.u32(gd::INODE_TABLE) as u64 != bb + 2
                || desc.u16(gd::FLAGS) & !(BG_INODE_ZEROED | BG_INODE_UNINIT | BG_BLOCK_UNINIT) != 0
            {
                return Err(Error::Unsupported("group layout"));
            }
            groups.push(desc);
        }

        let commit_blocks = options.commit_blocks.clamp(16, journal.capacity());
        let now = dev.now();
        let mut fs = Self {
            generation: sb.u32(sb::WTIME) ^ now.rotate_left(16),
            dev,
            cache,
            sb,
            sb_dirty: false,
            geo,
            groups,
            dirty_groups: BTreeSet::new(),
            seed,
            journal,
            freed: BTreeMap::new(),
            failed: false,
            committed_at: 0,
            commit_blocks,
            held: BTreeMap::new(),
            orphans: Vec::new(),
            unclean,
            replayed,
            busy: false,
        };
        fs.init_uninit_groups();
        // Mark it in use (as Linux does): needs_recovery until a clean unmount.
        let incompat = fs.sb.u32(sb::FEATURE_INCOMPAT);
        fs.sb.set_u32(sb::FEATURE_INCOMPAT, incompat | INCOMPAT_RECOVER);
        fs.sb.set_u32(sb::MTIME, now);
        let count = fs.sb.u16(sb::MNT_COUNT);
        fs.sb.set_u16(sb::MNT_COUNT, count.wrapping_add(1));
        fs.write_sb_direct().await?;
        fs.release_left_orphans().await?;
        Ok(fs)
    }

    /// Frees the files that were removed but in use when the power went (or the file system was
    /// left mounted), and ends what Linux did not of cutting a file (it is in the same list).
    async fn release_left_orphans(&mut self) -> Result<()> {
        let mut next = self.sb.u32(sb::LAST_ORPHAN);
        if next == 0 {
            return Ok(());
        }
        // Each is freed in one transaction with the list's new start. A list that leads
        // nowhere, or in a circle (what was freed is no orphan), ends there.
        while next >= FIRST_INO && next <= self.geo.total_inodes() {
            let mut inode = self.read_inode(next).await?;
            let ino = core::mem::replace(&mut next, inode.dtime());
            if inode.mode() == 0 || inode.links() == 0 && !self.inode_used(ino).await? {
                break;
            }
            self.set_first_orphan(next);
            if inode.links() == 0 {
                self.release(ino, inode).await?;
            } else {
                if inode.is_file() {
                    let blocks = inode.size().div_ceil(BLOCK_SIZE as u64) as u32;
                    self.extent_truncate(ino, &mut inode, blocks).await?;
                }
                inode.set_dtime(0);
                self.write_inode(ino, &mut inode).await?;
            }
            self.maybe_commit().await?;
        }
        self.set_first_orphan(0);
        self.commit().await
    }

    fn set_first_orphan(&mut self, ino: Ino) {
        self.sb.set_u32(sb::LAST_ORPHAN, ino);
        self.sb_dirty = true;
    }

    /// Groups e2fsck (or Linux) left uninitialized get their bitmaps built in the cache (dirty,
    /// so the next commit writes them) and lose the flag.
    fn init_uninit_groups(&mut self) {
        for g in 0..self.geo.groups {
            let flags = self.groups[g as usize].u16(gd::FLAGS);
            if flags & (BG_INODE_UNINIT | BG_BLOCK_UNINIT) == 0 {
                continue;
            }
            let bb = self.geo.block_bitmap(g);
            if flags & BG_BLOCK_UNINIT != 0 {
                let (used, count) = (self.geo.overhead(g), self.geo.group_blocks(g));
                let map = self.cache.zeroed(bb);
                for i in (0..used).chain(count..BLOCKS_PER_GROUP) {
                    map[(i / 8) as usize] |= 1 << (i % 8);
                }
            }
            if flags & BG_INODE_UNINIT != 0 {
                let map = self.cache.zeroed(bb + 1);
                for i in self.geo.inodes_per_group..(BLOCK_SIZE * 8) as u32 {
                    map[(i / 8) as usize] |= 1 << (i % 8);
                }
            }
            self.groups[g as usize].set_u16(gd::FLAGS, flags & !(BG_INODE_UNINIT | BG_BLOCK_UNINIT));
            self.dirty_groups.insert(g);
        }
    }

    /// Commits what is pending, marks the file system clean and hands the device back. Files
    /// that were removed while held ([`Self::hold`]) go now.
    pub async fn unmount(mut self) -> Result<D> {
        self.recover_cancelled();
        self.held.clear();
        while let Some(&ino) = self.orphans.last().filter(|_| !self.failed) {
            self.maybe_commit().await?;
            self.release_orphan(ino).await?;
        }
        self.commit().await?;
        let incompat = self.sb.u32(sb::FEATURE_INCOMPAT);
        self.sb.set_u32(sb::FEATURE_INCOMPAT, incompat & !INCOMPAT_RECOVER);
        self.write_sb_direct().await?;
        Ok(self.dev)
    }

    /// The device, for callers that keep other data on it.
    pub fn device(&mut self) -> &mut D {
        &mut self.dev
    }

    /// Writes the superblock to block 0 outside the journal (mount and unmount only, when the
    /// log is empty).
    async fn write_sb_direct(&mut self) -> Result<()> {
        let now = self.dev.now();
        self.sb.set_u32(sb::WTIME, now);
        self.sb.set_checksum();
        let mut block = vec![0u8; BLOCK_SIZE];
        self.dev.read(0, &mut block).await?;
        block[SB_OFFSET..SB_OFFSET + SB_SIZE].copy_from_slice(&self.sb.raw);
        self.dev.write(0, &block).await?;
        self.dev.flush().await?;
        self.cache.invalidate(0);
        Ok(())
    }

    /// What mount found: (not cleanly unmounted, a committed transaction replayed).
    pub fn mount_state(&self) -> (bool, bool) {
        (self.unclean, self.replayed)
    }

    pub fn stats(&self) -> Stats {
        Stats {
            blocks: self.geo.blocks,
            free_blocks: self.sb.free_blocks(),
            inodes: self.geo.total_inodes(),
            free_inodes: self.sb.free_inodes(),
        }
    }

    pub(crate) fn now(&self) -> u32 {
        self.dev.now()
    }

    pub(crate) fn time(&self) -> Time {
        self.dev.time()
    }

    /// Fails changes once a write failed.
    pub(crate) fn writable(&self) -> Result<()> {
        if self.failed { Err(Error::ReadOnly) } else { Ok(()) }
    }

    /// Commits the running transaction once it is large.
    pub(crate) async fn maybe_commit(&mut self) -> Result<()> {
        if self.cache.dirty_count() + self.dirty_groups.len() + 2 >= self.commit_blocks {
            self.commit().await?;
        }
        Ok(())
    }

    /// Commits the running transaction and makes everything written so far durable.
    pub async fn sync(&mut self) -> Result<()> {
        self.recover_cancelled();
        self.writable()?;
        self.commit().await
    }

    /// Every public operation starts here. A change or commit whose future was dropped before
    /// it finished left the running transaction half done: it must never commit, so it goes
    /// and the file system turns read-only, as after a failed write (the journal keeps the
    /// device as of the last commit).
    pub(crate) fn recover_cancelled(&mut self) {
        if self.busy {
            self.busy = false;
            self.failed = true;
            self.cache.discard_dirty();
        }
    }

    /// Starts a change: the change counter to hand to [`Self::end_change`].
    fn begin_change(&mut self) -> Result<u64> {
        self.recover_cancelled();
        self.writable()?;
        self.busy = true;
        Ok(self.cache.changes)
    }

    /// Ends a change. An error after it changed the running transaction makes the file
    /// system read-only: the half-done transaction never commits, and the journal keeps the
    /// device as of the last commit.
    fn end_change<T>(&mut self, before: u64, result: Result<T>) -> Result<T> {
        self.busy = false;
        if result.is_err() && self.cache.changes != before.max(self.committed_at) {
            self.failed = true;
            self.cache.discard_dirty();
        }
        result
    }

    /// Creates an empty file; [`Error::Exists`] when the name is taken.
    pub async fn create(&mut self, path: &str) -> Result<Ino> {
        let before = self.begin_change()?;
        let result = self.create_inner(path, 0o644, FT_REG).await;
        self.end_change(before, result)
    }

    /// [`Self::create`] with the permission bits `mode` (it gives 0o644).
    pub async fn create_with(&mut self, path: &str, mode: u16) -> Result<Ino> {
        let before = self.begin_change()?;
        let result = self.create_inner(path, mode, FT_REG).await;
        self.end_change(before, result)
    }

    /// Makes the name of a socket, with the permission bits `mode`: an inode without contents, for
    /// whoever serves such sockets to find by its number. [`Error::Exists`] when the name is taken.
    pub async fn make_socket(&mut self, path: &str, mode: u16) -> Result<Ino> {
        let before = self.begin_change()?;
        let result = self.create_inner(path, mode, FT_SOCK).await;
        self.end_change(before, result)
    }

    /// Makes the name of a pipe: as [`Self::make_socket`], for whoever serves named pipes.
    pub async fn make_fifo(&mut self, path: &str, mode: u16) -> Result<Ino> {
        let before = self.begin_change()?;
        let result = self.create_inner(path, mode, FT_FIFO).await;
        self.end_change(before, result)
    }

    /// Creates an empty directory; [`Error::Exists`] when the name is taken.
    pub async fn mkdir(&mut self, path: &str) -> Result<Ino> {
        let before = self.begin_change()?;
        let result = self.mkdir_inner(path, 0o755).await;
        self.end_change(before, result)
    }

    /// [`Self::mkdir`] with the permission bits `mode` (it gives 0o755).
    pub async fn mkdir_with(&mut self, path: &str, mode: u16) -> Result<Ino> {
        let before = self.begin_change()?;
        let result = self.mkdir_inner(path, mode).await;
        self.end_change(before, result)
    }

    /// Sets the permission bits, owner and times of `ino` that `changes` has.
    pub async fn change(&mut self, ino: Ino, changes: &Changes) -> Result<()> {
        let before = self.begin_change()?;
        let result = self.change_inner(ino, changes).await;
        self.end_change(before, result)
    }

    /// Keeps `ino` when its last name is removed (or replaced by [`Self::rename`]), as an open
    /// file is kept: it can be read and written until [`Self::let_go`] was called as often as
    /// this. Nothing is written for it: after a power loss a file without names is freed by the
    /// next mount.
    pub fn hold(&mut self, ino: Ino) {
        *self.held.entry(ino).or_insert(0) += 1;
    }

    /// Ends one [`Self::hold`] of `ino`; with the last, a file without names is freed.
    pub async fn let_go(&mut self, ino: Ino) -> Result<()> {
        let Some(count) = self.held.get_mut(&ino) else { return Ok(()) };
        *count -= 1;
        if *count > 0 {
            return Ok(());
        }
        self.held.remove(&ino);
        if !self.orphans.contains(&ino) {
            return Ok(());
        }
        let before = self.begin_change()?;
        let result = self.let_go_inner(ino).await;
        self.end_change(before, result)
    }

    /// The files that were removed and are still held.
    pub fn removed_but_held(&self) -> &[Ino] {
        &self.orphans
    }

    /// Gives the file `existing` a second name, `new` ([`Error::Exists`] when it is taken).
    /// Both names are equal afterwards; the file goes when its last name is removed. A
    /// directory cannot have one ([`Error::IsDir`]); a symbolic link is linked itself, not
    /// followed.
    pub async fn hard_link(&mut self, existing: &str, new: &str) -> Result<()> {
        let before = self.begin_change()?;
        let result = self.hard_link_inner(existing, new).await;
        self.end_change(before, result)
    }

    /// Creates the symbolic link `path` to `target`, which need not exist: an absolute path, or
    /// one relative to the link's directory, where `.` and `..` may be used. 1 to 4095 bytes
    /// ([`Error::BadTarget`]); up to 59 are kept in the inode and take no block.
    pub async fn symlink(&mut self, target: &str, path: &str) -> Result<Ino> {
        let before = self.begin_change()?;
        let result = self.symlink_inner(target.as_bytes(), path).await;
        self.end_change(before, result)
    }

    /// The target of the symbolic link `ino` (from [`Self::lookup_no_follow`]), as it was given.
    /// Bytes: Linux does not require UTF-8.
    pub async fn read_link(&mut self, ino: Ino) -> Result<Vec<u8>> {
        self.recover_cancelled();
        let inode = self.read_inode(ino).await?;
        if !inode.is_symlink() {
            return Err(Error::Unsupported("not a symbolic link"));
        }
        self.symlink_target(ino, &inode).await
    }

    /// Deletes a file, a symbolic link (not what it points at) or an empty directory. A file
    /// with other hard links only loses this name.
    pub async fn remove(&mut self, path: &str) -> Result<()> {
        let before = self.begin_change()?;
        let result = self.remove_inner(path).await;
        self.end_change(before, result)
    }

    /// Renames `from` to `to`, replacing a file (or an empty directory, when `from` is one)
    /// that `to` names. One transaction: after a crash either name holds it, never both or
    /// none. Symbolic links are renamed and replaced themselves, not followed. When both names
    /// are hard links to one file nothing changes and both stay, as POSIX has it.
    pub async fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        let before = self.begin_change()?;
        let result = self.rename_inner(from, to).await;
        self.end_change(before, result)
    }

    /// Writes `data` at `offset` (past the end leaves a hole that reads as zeros). Returns the
    /// bytes written: all of them, or fewer when the device fills up.
    pub async fn write_at(&mut self, ino: Ino, offset: u64, data: &[u8]) -> Result<usize> {
        let before = self.begin_change()?;
        let result = self.write_at_inner(ino, offset, data).await;
        self.end_change(before, result)
    }

    /// Sets the file's length: shorter frees the blocks past it, longer leaves a hole.
    pub async fn set_len(&mut self, ino: Ino, len: u64) -> Result<()> {
        let before = self.begin_change()?;
        let result = self.set_len_inner(ino, len).await;
        self.end_change(before, result)
    }

    /// Gives the file blocks for all of `offset..offset + len`, so that writing there needs no
    /// room any more. Holes become blocks of zeros; what is there stays, and a file that ends
    /// before the range does grows to its end. [`Error::NoSpace`], with nothing changed, when
    /// there is not room for all of it.
    ///
    /// Zeros are written, which takes time: at most `step` bytes' worth of blocks are looked at
    /// (at least one block). Returns where it got to, `offset + len` once all is done; or less
    /// than a step further when the extent tree itself found no room.
    pub async fn allocate(&mut self, ino: Ino, offset: u64, len: u64, step: u64) -> Result<u64> {
        let before = self.begin_change()?;
        let result = self.allocate_inner(ino, offset, len, step).await;
        self.end_change(before, result)
    }

    // ---- inodes ----

    pub(crate) fn inode_location(&self, ino: Ino) -> Result<(u64, usize)> {
        if ino == 0 || ino > self.geo.total_inodes() {
            return Err(Error::Corrupt("inode number"));
        }
        let g = (ino - 1) / self.geo.inodes_per_group;
        let index = (ino - 1) % self.geo.inodes_per_group;
        let block = self.geo.block_bitmap(g) + 2 + (index / INODES_PER_BLOCK) as u64;
        Ok((block, (index % INODES_PER_BLOCK) as usize * INODE_SIZE))
    }

    pub(crate) async fn read_inode(&mut self, ino: Ino) -> Result<Inode> {
        read_inode_raw(&mut self.dev, &mut self.cache, &self.geo, self.seed, ino).await
    }

    pub(crate) async fn write_inode(&mut self, ino: Ino, inode: &mut Inode) -> Result<()> {
        inode.set_checksum(self.seed, ino);
        let (block, at) = self.inode_location(ino)?;
        let data = self.cache.get_mut(&mut self.dev, block).await?;
        data[at..at + INODE_SIZE].copy_from_slice(&inode.raw);
        Ok(())
    }

    pub(crate) fn next_generation(&mut self) -> u32 {
        self.generation = self.generation.wrapping_mul(1_103_515_245).wrapping_add(12345);
        self.generation
    }

    pub(crate) fn group_of_ino(&self, ino: Ino) -> u32 {
        (ino - 1) / self.geo.inodes_per_group
    }

    // ---- paths ----

    /// The inode `path` names, from the root, through symbolic links (the last component too
    /// only if `follow_last`). `Ok(None)` when only the last component is missing. Takes `.`
    /// and `..`, which link targets may hold; callers refuse them in paths they are given.
    async fn walk(&mut self, path: &[u8], follow_last: bool) -> Result<Option<Ino>> {
        let mut ino = ROOT_INO;
        let mut followed = 0;
        // What is left to walk is `rest[at..]`.
        let mut rest = Cow::Borrowed(path);
        let mut at = 0;
        loop {
            while rest.get(at) == Some(&b'/') {
                at += 1;
            }
            if at == rest.len() {
                return Ok(Some(ino));
            }
            let end = rest[at..].iter().position(|&b| b == b'/').map_or(rest.len(), |n| at + n);
            let last = rest[end..].iter().all(|&b| b == b'/');
            let inode = self.read_inode(ino).await?;
            if !inode.is_dir() {
                return Err(Error::NotDir);
            }
            if inode.flags() & INDEX_FL != 0 {
                return Err(Error::Unsupported("hashed directory"));
            }
            let name = &rest[at..end];
            if name.len() > 255 {
                return Err(Error::BadName);
            }
            let Some((child, ft)) = self.dir_lookup(ino, &inode, name).await? else {
                return if last { Ok(None) } else { Err(Error::NotFound) };
            };
            at = end;
            if ft != FT_SYMLINK || last && !follow_last {
                ino = child;
                continue;
            }
            followed += 1;
            if followed > MAX_FOLLOW {
                return Err(Error::LinkLoop);
            }
            let link = self.read_inode(child).await?;
            let mut target = self.symlink_target(child, &link).await?;
            // A relative target goes on from the link's directory, which `ino` still is.
            if target[0] == b'/' {
                ino = ROOT_INO;
            }
            target.extend_from_slice(&rest[end..]);
            rest = Cow::Owned(target);
            at = 0;
        }
    }

    /// The target of a symbolic link, checked.
    pub(crate) async fn symlink_target(&mut self, ino: Ino, inode: &Inode) -> Result<Vec<u8>> {
        if !inode.is_symlink() {
            return Err(Error::Corrupt("entry of a symbolic link, inode of something else"));
        }
        let size = inode.size();
        let fast = inode.is_fast_symlink();
        // Both kinds leave room for the NUL Linux ends them with.
        if size == 0 || size >= if fast { I_BLOCK.len() } else { BLOCK_SIZE } as u64 {
            return Err(Error::Corrupt("symbolic link size"));
        }
        let size = size as usize;
        let target = if fast {
            inode.i_block()[..size].to_vec()
        } else {
            let Mapping::Mapped(p, _) = self.extent_map(ino, inode, 0).await? else {
                return Err(Error::Corrupt("symbolic link without its block"));
            };
            let mut block = vec![0u8; BLOCK_SIZE];
            self.dev.read(p, &mut block).await?;
            block.truncate(size);
            block
        };
        if target.contains(&0) {
            return Err(Error::Corrupt("symbolic link target"));
        }
        Ok(target)
    }

    /// `path`'s parent directory (which must exist) and last component.
    async fn resolve_parent<'p>(&mut self, path: &'p str) -> Result<(Ino, Inode, &'p [u8])> {
        let path = path.trim_end_matches('/');
        let (parent, name) = match path.rfind('/') {
            Some(i) => (&path[..i], &path[i + 1..]),
            None => ("", path),
        };
        let name = name.as_bytes();
        check_name(name)?;
        for name in components(parent) {
            check_name(name)?;
        }
        let ino = self.walk(parent.as_bytes(), true).await?.ok_or(Error::NotFound)?;
        let inode = self.read_inode(ino).await?;
        if !inode.is_dir() {
            return Err(Error::NotDir);
        }
        if inode.flags() & INDEX_FL != 0 {
            return Err(Error::Unsupported("hashed directory"));
        }
        Ok((ino, inode, name))
    }

    /// The inode at `path`; `Ok(None)` when its last component does not exist (a missing
    /// directory on the way is [`Error::NotFound`]). Follows symbolic links: for one that
    /// points nowhere the same holds of its target.
    pub async fn lookup(&mut self, path: &str) -> Result<Option<Ino>> {
        self.lookup_inner(path, true).await
    }

    /// [`Self::lookup`], but a symbolic link as the last component is not followed: this
    /// returns the link's own inode, for [`Self::read_link`] and [`Self::metadata`].
    pub async fn lookup_no_follow(&mut self, path: &str) -> Result<Option<Ino>> {
        self.lookup_inner(path, false).await
    }

    async fn lookup_inner(&mut self, path: &str, follow: bool) -> Result<Option<Ino>> {
        self.recover_cancelled();
        for name in components(path) {
            check_name(name)?;
        }
        self.walk(path.as_bytes(), follow).await
    }

    pub async fn metadata(&mut self, ino: Ino) -> Result<Metadata> {
        self.recover_cancelled();
        let inode = self.live_inode(ino).await?;
        let kind = if inode.is_dir() {
            Kind::Dir
        } else if inode.is_file() {
            Kind::File
        } else if inode.is_symlink() {
            Kind::Symlink
        } else {
            Kind::Other
        };
        Ok(Metadata {
            kind,
            size: inode.size(),
            links: inode.links() as u32,
            mtime: inode.mtime(),
            format: inode.mode() & S_IFMT,
            mode: inode.mode() & 0o7777,
            uid: inode.uid(),
            gid: inode.gid(),
            modified: inode.modified(),
            changed: inode.changed(),
            accessed: inode.accessed(),
        })
    }

    /// Calls `f` for each entry of the directory `ino` (`.` and `..` left out) until it
    /// returns `false`.
    pub async fn read_dir(&mut self, ino: Ino, f: impl FnMut(&DirEntry) -> bool) -> Result<()> {
        self.read_dir_from(ino, 0, f).await
    }

    /// Like [`read_dir`](Self::read_dir), but only the entries whose place is `from` or after it.
    /// Read in parts like this, a directory shows every entry that is there all the while once,
    /// though others be added and removed between the parts.
    pub async fn read_dir_from(&mut self, ino: Ino, from: u64, mut f: impl FnMut(&DirEntry) -> bool) -> Result<()> {
        self.recover_cancelled();
        let inode = self.live_inode(ino).await?;
        if !inode.is_dir() {
            return Err(Error::NotDir);
        }
        self.dir_for_each(ino, &inode, from, |place, name, ino, ft| {
            if name == b"." || name == b".." {
                return true;
            }
            let kind = match ft {
                FT_REG => Kind::File,
                FT_DIR => Kind::Dir,
                FT_SYMLINK => Kind::Symlink,
                _ => Kind::Other,
            };
            f(&DirEntry { name, ino, kind, place })
        }).await
    }

    // ---- creating and removing ----

    /// `ft`: what it is, a file, a socket or a pipe.
    async fn create_inner(&mut self, path: &str, mode: u16, ft: u8) -> Result<Ino> {
        self.writable()?;
        self.maybe_commit().await?;
        let (dir, mut dir_inode, name) = self.resolve_parent(path).await?;
        if self.dir_lookup(dir, &dir_inode, name).await?.is_some() {
            return Err(Error::Exists);
        }
        let ino = self.alloc_inode(false, self.group_of_ino(dir)).await?;
        let now = self.time();
        let generation = self.next_generation();
        let mut inode = match ft {
            FT_SOCK => Inode::new_name(S_IFSOCK, mode, now, generation),
            FT_FIFO => Inode::new_name(S_IFIFO, mode, now, generation),
            _ => Inode::new(S_IFREG | mode & 0o7777, now, generation),
        };
        self.write_inode(ino, &mut inode).await?;
        self.dir_add(dir, &mut dir_inode, name, ino, ft).await?;
        dir_inode.touch(now);
        self.write_inode(dir, &mut dir_inode).await?;
        Ok(ino)
    }

    async fn mkdir_inner(&mut self, path: &str, mode: u16) -> Result<Ino> {
        self.writable()?;
        self.maybe_commit().await?;
        let (dir, mut dir_inode, name) = self.resolve_parent(path).await?;
        if self.dir_lookup(dir, &dir_inode, name).await?.is_some() {
            return Err(Error::Exists);
        }
        if dir_inode.links() >= LINK_MAX {
            return Err(Error::NoSpace);
        }
        let ino = self.alloc_inode(true, self.group_of_ino(dir)).await?;
        let now = self.time();
        let generation = self.next_generation();
        let mut inode = Inode::new(S_IFDIR | mode & 0o7777, now, generation);
        inode.set_links(2);
        let goal = self.geo.group_start(self.group_of_ino(ino));
        let (block, _) = match self.alloc_blocks(goal, 1).await {
            Ok(b) => b,
            Err(e) => {
                self.free_inode(ino, true).await?;
                return Err(e);
            }
        };
        let seed = Inode::seed(self.seed, ino, generation);
        dir::init_block(self.cache.zeroed(block), ino, dir, seed);
        self.extent_insert(ino, &mut inode, 0, block, 1).await?;
        inode.add_blocks(1);
        inode.set_size(BLOCK_SIZE as u64);
        self.write_inode(ino, &mut inode).await?;
        self.dir_add(dir, &mut dir_inode, name, ino, FT_DIR).await?;
        dir_inode.set_links(dir_inode.links() + 1);
        dir_inode.touch(now);
        self.write_inode(dir, &mut dir_inode).await?;
        Ok(ino)
    }

    async fn hard_link_inner(&mut self, existing: &str, new: &str) -> Result<()> {
        self.writable()?;
        self.maybe_commit().await?;
        let (from_dir, from_dir_inode, from_name) = self.resolve_parent(existing).await?;
        let (ino, ft) = self.dir_lookup(from_dir, &from_dir_inode, from_name).await?.ok_or(Error::NotFound)?;
        let mut inode = self.read_inode(ino).await?;
        if inode.is_dir() {
            return Err(Error::IsDir);
        }
        let (dir, mut dir_inode, name) = self.resolve_parent(new).await?;
        if self.dir_lookup(dir, &dir_inode, name).await?.is_some() {
            return Err(Error::Exists);
        }
        if inode.links() >= LINK_MAX {
            return Err(Error::TooManyLinks);
        }
        let now = self.time();
        self.dir_add(dir, &mut dir_inode, name, ino, ft).await?;
        dir_inode.touch(now);
        self.write_inode(dir, &mut dir_inode).await?;
        inode.set_links(inode.links() + 1);
        inode.touch_ctime(now);
        self.write_inode(ino, &mut inode).await
    }

    async fn symlink_inner(&mut self, target: &[u8], path: &str) -> Result<Ino> {
        self.writable()?;
        if target.is_empty() || target.len() >= BLOCK_SIZE || target.contains(&0) {
            return Err(Error::BadTarget);
        }
        self.maybe_commit().await?;
        let (dir, mut dir_inode, name) = self.resolve_parent(path).await?;
        if self.dir_lookup(dir, &dir_inode, name).await?.is_some() {
            return Err(Error::Exists);
        }
        if self.sb.free_inodes() == 0 {
            return Err(Error::NoSpace);
        }
        // A long target takes a block, allocated before anything changes: a full device then
        // fails this call only.
        let block = if target.len() >= I_BLOCK.len() {
            let g = self.group_of_ino(dir);
            let goal = self.geo.group_start(g) + self.geo.overhead(g) as u64;
            Some(self.alloc_blocks(goal, 1).await?.0)
        } else {
            None
        };
        let ino = self.alloc_inode(false, self.group_of_ino(dir)).await?;
        let now = self.time();
        let generation = self.next_generation();
        let mut inode = match block {
            None => Inode::new_fast_symlink(target, now, generation),
            Some(p) => {
                // File data, as Linux has it: on the device before the transaction commits,
                // not in the journal.
                let mut data = vec![0u8; BLOCK_SIZE];
                data[..target.len()].copy_from_slice(target);
                self.dev.write(p, &data).await?;
                let mut inode = Inode::new(S_IFLNK | 0o777, now, generation);
                self.extent_insert(ino, &mut inode, 0, p, 1).await?;
                inode.add_blocks(1);
                inode.set_size(target.len() as u64);
                inode
            }
        };
        self.write_inode(ino, &mut inode).await?;
        self.dir_add(dir, &mut dir_inode, name, ino, FT_SYMLINK).await?;
        dir_inode.touch(now);
        self.write_inode(dir, &mut dir_inode).await?;
        Ok(ino)
    }

    async fn change_inner(&mut self, ino: Ino, changes: &Changes) -> Result<()> {
        self.maybe_commit().await?;
        let mut inode = self.live_inode(ino).await?;
        if let Some(mode) = changes.mode {
            inode.set_permissions(mode);
        }
        if let Some(id) = changes.uid {
            inode.set_uid(id);
        }
        if let Some(id) = changes.gid {
            inode.set_gid(id);
        }
        if let Some(t) = changes.accessed {
            inode.set_accessed(t);
        }
        if let Some(t) = changes.modified {
            inode.set_modified(t);
        }
        inode.touch_ctime(self.time());
        self.write_inode(ino, &mut inode).await
    }

    async fn let_go_inner(&mut self, ino: Ino) -> Result<()> {
        self.maybe_commit().await?;
        self.release_orphan(ino).await
    }

    /// Takes `ino` out of the list of orphans and frees it.
    async fn release_orphan(&mut self, ino: Ino) -> Result<()> {
        let at = self.orphans.iter().position(|&o| o == ino).ok_or(Error::NotFound)?;
        let inode = self.read_inode(ino).await?;
        match at.checked_sub(1).map(|before| self.orphans[before]) {
            None => self.set_first_orphan(inode.dtime()),
            Some(before) => {
                let mut before_inode = self.read_inode(before).await?;
                before_inode.set_dtime(inode.dtime());
                self.write_inode(before, &mut before_inode).await?;
            }
        }
        self.release(ino, inode).await?;
        self.orphans.remove(at);
        Ok(())
    }

    /// One name of `ino` is gone: frees the inode if it was the last, unless it is held.
    async fn drop_link(&mut self, ino: Ino, mut inode: Inode) -> Result<()> {
        if inode.is_dir() || inode.links() <= 1 {
            if !self.held.contains_key(&ino) {
                return self.release(ino, inode).await;
            }
            // As Linux keeps it: first in the list of orphans, which a mount frees.
            inode.set_links(0);
            inode.set_dtime(self.sb.u32(sb::LAST_ORPHAN));
            inode.touch_ctime(self.time());
            self.write_inode(ino, &mut inode).await?;
            self.set_first_orphan(ino);
            self.orphans.insert(0, ino);
            return Ok(());
        }
        inode.set_links(inode.links() - 1);
        let now = self.time();
        inode.touch_ctime(now);
        self.write_inode(ino, &mut inode).await
    }

    /// Frees an inode and everything it holds (its last link is gone).
    async fn release(&mut self, ino: Ino, mut inode: Inode) -> Result<()> {
        if inode.maps_blocks() {
            self.extent_truncate(ino, &mut inode, 0).await?;
        }
        let dir = inode.is_dir();
        inode.set_links(0);
        inode.set_size(0);
        inode.set_dtime(self.now());
        self.write_inode(ino, &mut inode).await?;
        self.free_inode(ino, dir).await
    }

    async fn remove_inner(&mut self, path: &str) -> Result<()> {
        self.writable()?;
        self.maybe_commit().await?;
        let (dir, mut dir_inode, name) = self.resolve_parent(path).await?;
        let (ino, _) = self.dir_lookup(dir, &dir_inode, name).await?.ok_or(Error::NotFound)?;
        let inode = self.read_inode(ino).await?;
        if inode.is_dir() && !self.dir_is_empty(ino, &inode).await? {
            return Err(Error::NotEmpty);
        }
        self.dir_remove(dir, &dir_inode, name).await?;
        let now = self.time();
        if inode.is_dir() {
            dir_inode.set_links(dir_inode.links() - 1);
        }
        dir_inode.touch(now);
        self.write_inode(dir, &mut dir_inode).await?;
        self.drop_link(ino, inode).await
    }

    async fn rename_inner(&mut self, from: &str, to: &str) -> Result<()> {
        self.writable()?;
        self.maybe_commit().await?;
        let (from_dir, from_dir_inode, from_name) = self.resolve_parent(from).await?;
        let (ino, ft) = self.dir_lookup(from_dir, &from_dir_inode, from_name).await?.ok_or(Error::NotFound)?;
        let (to_dir, to_dir_inode, to_name) = self.resolve_parent(to).await?;
        if from_dir == to_dir && from_name == to_name {
            return Ok(());
        }
        let inode = self.read_inode(ino).await?;
        let moving_dir = inode.is_dir();
        if moving_dir && from_dir != to_dir {
            // Not into itself: walk up from the new parent.
            let mut up = to_dir;
            while up != ROOT_INO {
                if up == ino {
                    return Err(Error::BadName);
                }
                let up_inode = self.read_inode(up).await?;
                up = self.dir_lookup(up, &up_inode, b"..").await?.ok_or(Error::Corrupt("no .."))?.0;
            }
        }
        let replaced = self.dir_lookup(to_dir, &to_dir_inode, to_name).await?;
        if let Some((old, _)) = replaced {
            if old == ino {
                return Ok(());
            }
            let old_inode = self.read_inode(old).await?;
            match (moving_dir, old_inode.is_dir()) {
                (false, true) => return Err(Error::IsDir),
                (true, false) => return Err(Error::NotDir),
                (true, true) if !self.dir_is_empty(old, &old_inode).await? => return Err(Error::NotEmpty),
                _ => {}
            }
        }
        let now = self.time();
        // The new name first, then the old one goes; the parents' inodes are re-read as each
        // step changes them.
        let mut to_dir_inode = to_dir_inode;
        if let Some((old, _)) = replaced {
            self.dir_set_entry(to_dir, &to_dir_inode, to_name, ino, ft).await?;
            let old_inode = self.read_inode(old).await?;
            if old_inode.is_dir() {
                to_dir_inode.set_links(to_dir_inode.links() - 1);
            }
            self.drop_link(old, old_inode).await?;
        } else {
            self.dir_add(to_dir, &mut to_dir_inode, to_name, ino, ft).await?;
        }
        if moving_dir && from_dir != to_dir {
            to_dir_inode.set_links(to_dir_inode.links() + 1);
        }
        to_dir_inode.touch(now);
        self.write_inode(to_dir, &mut to_dir_inode).await?;

        let mut from_dir_inode = self.read_inode(from_dir).await?;
        self.dir_remove(from_dir, &from_dir_inode, from_name).await?;
        if moving_dir && from_dir != to_dir {
            from_dir_inode.set_links(from_dir_inode.links() - 1);
            let moved = self.read_inode(ino).await?;
            self.dir_set_entry(ino, &moved, b"..", to_dir, FT_DIR).await?;
        }
        from_dir_inode.touch(now);
        self.write_inode(from_dir, &mut from_dir_inode).await?;
        Ok(())
    }

    // ---- file contents ----

    /// An inode that is in use: one that was freed is [`Error::NotFound`], whatever number the
    /// caller kept.
    async fn live_inode(&mut self, ino: Ino) -> Result<Inode> {
        let inode = self.read_inode(ino).await?;
        if inode.mode() == 0 || inode.links() == 0 && !self.orphans.contains(&ino) {
            return Err(Error::NotFound);
        }
        Ok(inode)
    }

    async fn file_inode(&mut self, ino: Ino) -> Result<Inode> {
        let inode = self.live_inode(ino).await?;
        if inode.is_dir() {
            return Err(Error::IsDir);
        }
        if !inode.is_file() {
            return Err(Error::Unsupported("not a regular file"));
        }
        Ok(inode)
    }

    /// Reads from `offset`; returns the bytes read (fewer at the end of the file).
    pub async fn read_at(&mut self, ino: Ino, offset: u64, buf: &mut [u8]) -> Result<usize> {
        self.recover_cancelled();
        let inode = self.file_inode(ino).await?;
        let size = inode.size();
        if offset >= size {
            return Ok(0);
        }
        let len = buf.len().min((size - offset) as usize);
        let bs = BLOCK_SIZE as u64;
        let mut done = 0usize;
        let mut tmp: Option<Vec<u8>> = None;
        while done < len {
            let pos = offset + done as u64;
            let lblk = (pos / bs) as u32;
            let in_block = (pos % bs) as usize;
            let mapping = self.extent_map(ino, &inode, lblk).await?;
            let run = match mapping {
                Mapping::Mapped(_, run) | Mapping::Hole(run) => run as u64,
            };
            // Bytes this mapping covers from `pos`.
            let span = (run * bs - in_block as u64).min((len - done) as u64) as usize;
            let out = &mut buf[done..done + span];
            match mapping {
                Mapping::Hole(_) => out.fill(0),
                Mapping::Mapped(pblk, _) => {
                    let head = if in_block != 0 { (BLOCK_SIZE - in_block).min(span) } else { 0 };
                    let whole = (span - head) / BLOCK_SIZE;
                    let tail = span - head - whole * BLOCK_SIZE;
                    let tmp = tmp.get_or_insert_with(|| vec![0; BLOCK_SIZE]);
                    let mut p = pblk;
                    if head > 0 {
                        self.dev.read(p, tmp).await?;
                        out[..head].copy_from_slice(&tmp[in_block..in_block + head]);
                        p += 1;
                    }
                    if whole > 0 {
                        self.dev.read(p, &mut out[head..head + whole * BLOCK_SIZE]).await?;
                        p += whole as u64;
                    }
                    if tail > 0 {
                        self.dev.read(p, tmp).await?;
                        out[span - tail..].copy_from_slice(&tmp[..tail]);
                    }
                }
            }
            done += span;
        }
        Ok(len)
    }

    /// Where a new block for logical block `lblk` of `ino` should go: after the block before
    /// it, else at the start of the inode's group.
    async fn data_goal(&mut self, ino: Ino, inode: &Inode, lblk: u32) -> Result<u64> {
        if lblk > 0 {
            if let Mapping::Mapped(p, _) = self.extent_map(ino, inode, lblk - 1).await? {
                return Ok(p + 1);
            }
        }
        let g = self.group_of_ino(ino);
        Ok(self.geo.group_start(g) + self.geo.overhead(g) as u64)
    }

    async fn write_at_inner(&mut self, ino: Ino, offset: u64, data: &[u8]) -> Result<usize> {
        self.writable()?;
        let bs = BLOCK_SIZE as u64;
        let end = offset.checked_add(data.len() as u64).ok_or(Error::TooLarge)?;
        if end.div_ceil(bs) > u32::MAX as u64 {
            return Err(Error::TooLarge);
        }
        let mut done = 0usize;
        let mut tmp = vec![0u8; BLOCK_SIZE];
        while done < data.len() {
            self.maybe_commit().await?;
            let mut inode = self.file_inode(ino).await?;
            let pos = offset + done as u64;
            let lblk = (pos / bs) as u32;
            let in_block = (pos % bs) as usize;
            let left = data.len() - done;
            let blocks_left = ((in_block + left) as u64).div_ceil(bs) as u32;
            let want = blocks_left.min(WRITE_STEP);
            let (pblk, run, fresh) = match self.extent_map(ino, &inode, lblk).await? {
                Mapping::Mapped(p, run) => (p, run.min(want), false),
                Mapping::Hole(hole) => {
                    let goal = self.data_goal(ino, &inode, lblk).await?;
                    match self.alloc_blocks(goal, hole.min(want)).await {
                        Ok((p, n)) => (p, n, true),
                        Err(Error::NoSpace) if done > 0 => break,
                        Err(e) => return Err(e),
                    }
                }
            };
            let span = ((run as u64 * bs) as usize - in_block).min(left);
            let src = &data[done..done + span];
            if let Err(e) = self.write_blocks(pblk, in_block, src, fresh, &mut tmp).await {
                self.failed = true;
                return Err(e);
            }
            if fresh {
                if let Err(e) = self.extent_insert(ino, &mut inode, lblk, pblk, run).await {
                    self.free_blocks(pblk, run).await?;
                    if e == Error::NoSpace && done > 0 {
                        break;
                    }
                    return Err(e);
                }
                inode.add_blocks(run as i64);
            }
            done += span;
            let now = self.time();
            inode.touch(now);
            if pos + span as u64 > inode.size() {
                inode.set_size(pos + span as u64);
            }
            self.write_inode(ino, &mut inode).await?;
        }
        Ok(done)
    }

    /// Writes `src` into the blocks from `pblk` on, starting `in_block` bytes into the first.
    /// `fresh` blocks were just allocated: their bytes outside `src` become zeros; otherwise
    /// they are kept (read first).
    async fn write_blocks(&mut self, pblk: u64, in_block: usize, src: &[u8], fresh: bool, tmp: &mut [u8]) -> Result<()> {
        let head = if in_block != 0 { (BLOCK_SIZE - in_block).min(src.len()) } else { 0 };
        let whole = (src.len() - head) / BLOCK_SIZE;
        let tail = src.len() - head - whole * BLOCK_SIZE;
        let mut p = pblk;
        if head > 0 {
            if fresh { tmp.fill(0) } else { self.dev.read(p, tmp).await? }
            tmp[in_block..in_block + head].copy_from_slice(&src[..head]);
            self.dev.write(p, tmp).await?;
            p += 1;
        }
        if whole > 0 {
            self.dev.write(p, &src[head..head + whole * BLOCK_SIZE]).await?;
            p += whole as u64;
        }
        if tail > 0 {
            if fresh { tmp.fill(0) } else { self.dev.read(p, tmp).await? }
            tmp[..tail].copy_from_slice(&src[src.len() - tail..]);
            self.dev.write(p, tmp).await?;
        }
        Ok(())
    }

    async fn allocate_inner(&mut self, ino: Ino, offset: u64, len: u64, step: u64) -> Result<u64> {
        self.writable()?;
        let bs = BLOCK_SIZE as u64;
        let end = offset.checked_add(len).ok_or(Error::TooLarge)?;
        if end.div_ceil(bs) > u32::MAX as u64 {
            return Err(Error::TooLarge);
        }
        let mut inode = self.file_inode(ino).await?;
        let (first, last) = ((offset / bs) as u32, end.div_ceil(bs) as u32);
        // Whether there is room for all of it, before anything is changed.
        let (mut at, mut missing) = (first, 0u64);
        while at < last {
            let run = match self.extent_map(ino, &inode, at).await? {
                Mapping::Mapped(_, run) => run.min(last - at),
                Mapping::Hole(run) => {
                    let run = run.min(last - at);
                    missing += run as u64;
                    run
                }
            };
            at += run;
        }
        if missing > self.sb.free_blocks().saturating_sub(META_RESERVE) {
            return Err(Error::NoSpace);
        }
        let last = last.min(first.saturating_add(step.div_ceil(bs).clamp(1, u32::MAX as u64) as u32));
        let mut zeros = Vec::new();
        let mut at = first;
        while at < last {
            self.maybe_commit().await?;
            let run = match self.extent_map(ino, &inode, at).await? {
                Mapping::Mapped(_, run) => run.min(last - at),
                Mapping::Hole(hole) => {
                    let goal = self.data_goal(ino, &inode, at).await?;
                    let (pblk, run) = match self.alloc_blocks(goal, hole.min(last - at).min(ZERO_STEP)).await {
                        Ok(found) => found,
                        Err(Error::NoSpace) if at > first => break,
                        Err(e) => return Err(e),
                    };
                    zeros.resize(ZERO_STEP as usize * BLOCK_SIZE, 0u8);
                    if let Err(e) = self.dev.write(pblk, &zeros[..run as usize * BLOCK_SIZE]).await {
                        self.failed = true;
                        return Err(e.into());
                    }
                    if let Err(e) = self.extent_insert(ino, &mut inode, at, pblk, run).await {
                        self.free_blocks(pblk, run).await?;
                        if e == Error::NoSpace && at > first {
                            break;
                        }
                        return Err(e);
                    }
                    inode.add_blocks(run as i64);
                    run
                }
            };
            at += run;
            // The size with every step: a file has no blocks past its end.
            let reached = (at as u64 * bs).min(end);
            if reached > inode.size() {
                inode.set_size(reached);
            }
            let now = self.time();
            inode.touch(now);
            self.write_inode(ino, &mut inode).await?;
        }
        Ok((at as u64 * bs).min(end))
    }

    async fn set_len_inner(&mut self, ino: Ino, len: u64) -> Result<()> {
        self.writable()?;
        self.maybe_commit().await?;
        let mut inode = self.file_inode(ino).await?;
        let bs = BLOCK_SIZE as u64;
        if len.div_ceil(bs) > u32::MAX as u64 {
            return Err(Error::TooLarge);
        }
        if len < inode.size() {
            self.extent_truncate(ino, &mut inode, len.div_ceil(bs) as u32).await?;
            // The rest of the last block becomes zeros, as bytes past the end always are.
            let in_block = (len % bs) as usize;
            if in_block != 0 {
                if let Mapping::Mapped(p, _) = self.extent_map(ino, &inode, (len / bs) as u32).await? {
                    let mut tmp = vec![0u8; BLOCK_SIZE];
                    self.dev.read(p, &mut tmp).await?;
                    tmp[in_block..].fill(0);
                    self.dev.write(p, &tmp).await?;
                }
            }
        }
        inode.set_size(len);
        let now = self.time();
        inode.touch(now);
        self.write_inode(ino, &mut inode).await
    }
}

/// Reads inode `ino` through `cache` and checks its checksum (an all-zero inode, never used,
/// passes).
pub(crate) async fn read_inode_raw<D: BlockDevice>(dev: &mut D, cache: &mut Cache, geo: &Geometry, seed: u32, ino: Ino) -> Result<Inode> {
    if ino == 0 || ino > geo.total_inodes() {
        return Err(Error::Corrupt("inode number"));
    }
    let g = (ino - 1) / geo.inodes_per_group;
    let index = (ino - 1) % geo.inodes_per_group;
    let block = geo.block_bitmap(g) + 2 + (index / INODES_PER_BLOCK) as u64;
    let at = (index % INODES_PER_BLOCK) as usize * INODE_SIZE;
    let data = cache.get(dev, block).await?;
    let inode = Inode { raw: data[at..at + INODE_SIZE].try_into().unwrap() };
    if !inode.checksum_ok(seed, ino) && inode.raw.iter().any(|&b| b != 0) {
        return Err(Error::Corrupt("inode checksum"));
    }
    Ok(inode)
}
