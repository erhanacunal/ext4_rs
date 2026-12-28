//! One inode (256 bytes): its fields and checksum.

use crate::bytes::*;
use crate::crc32c::crc32c;
use crate::Time;
use crate::layout::{EXTRA_ISIZE, INODE_SIZE};

pub const S_IFMT: u16 = 0xF000;
pub const S_IFREG: u16 = 0x8000;
pub const S_IFDIR: u16 = 0x4000;
pub const S_IFLNK: u16 = 0xA000;
pub const S_IFSOCK: u16 = 0xC000;
pub const S_IFIFO: u16 = 0x1000;
/// `i_flags`: the inode maps its blocks with an extent tree.
pub const EXTENTS_FL: u32 = 0x80000;
/// `i_flags`: a hashed (htree) directory, which this crate cannot update.
pub const INDEX_FL: u32 = 0x1000;

mod off {
    pub const MODE: usize = 0x0;
    pub const UID_LO: usize = 0x2;
    pub const SIZE_LO: usize = 0x4;
    pub const ATIME: usize = 0x8;
    pub const CTIME: usize = 0xC;
    pub const MTIME: usize = 0x10;
    pub const DTIME: usize = 0x14;
    pub const GID_LO: usize = 0x18;
    pub const LINKS: usize = 0x1A;
    pub const BLOCKS_LO: usize = 0x1C;
    pub const FLAGS: usize = 0x20;
    pub const BLOCK: usize = 0x28;
    pub const GENERATION: usize = 0x64;
    pub const FILE_ACL_LO: usize = 0x68;
    pub const SIZE_HI: usize = 0x6C;
    pub const BLOCKS_HI: usize = 0x74;
    pub const UID_HI: usize = 0x78;
    pub const GID_HI: usize = 0x7A;
    pub const CHECKSUM_LO: usize = 0x7C;
    pub const EXTRA_ISIZE: usize = 0x80;
    pub const CHECKSUM_HI: usize = 0x82;
    pub const CTIME_EXTRA: usize = 0x84;
    pub const MTIME_EXTRA: usize = 0x88;
    pub const ATIME_EXTRA: usize = 0x8C;
    pub const CRTIME: usize = 0x90;
    pub const CRTIME_EXTRA: usize = 0x94;
}

/// Where a time is: its seconds (32 bits, signed), and the field with two more bits of them and
/// the nanoseconds.
type TimeAt = (usize, usize);
const ACCESSED: TimeAt = (off::ATIME, off::ATIME_EXTRA);
const CHANGED: TimeAt = (off::CTIME, off::CTIME_EXTRA);
const MODIFIED: TimeAt = (off::MTIME, off::MTIME_EXTRA);
const CREATED: TimeAt = (off::CRTIME, off::CRTIME_EXTRA);

/// The `i_block` area: the root of the extent tree.
pub const I_BLOCK: core::ops::Range<usize> = off::BLOCK..off::BLOCK + 60;

#[derive(Clone)]
pub struct Inode {
    pub raw: [u8; INODE_SIZE],
}

impl Inode {
    pub fn zeroed() -> Self {
        Self { raw: [0; INODE_SIZE] }
    }

    /// A new inode of `mode`, timestamps `now`, links 1, an empty extent tree.
    pub fn new(mode: u16, now: Time, generation: u32) -> Self {
        let mut i = Self::zeroed();
        set_le16(&mut i.raw, off::MODE, mode);
        for at in [ACCESSED, CHANGED, MODIFIED, CREATED] {
            i.set_time(at, now);
        }
        set_le16(&mut i.raw, off::LINKS, 1);
        set_le32(&mut i.raw, off::FLAGS, EXTENTS_FL);
        set_le32(&mut i.raw, off::GENERATION, generation);
        set_le16(&mut i.raw, off::EXTRA_ISIZE, EXTRA_ISIZE);
        crate::extent::init_root(i.i_block_mut());
        i
    }

    /// The name of a socket or a pipe (`format`: [`S_IFSOCK`], [`S_IFIFO`]), with the permission
    /// bits `mode`: it maps no blocks.
    pub fn new_name(format: u16, mode: u16, now: Time, generation: u32) -> Self {
        let mut i = Self::new(format | mode & 0o7777, now, generation);
        set_le32(&mut i.raw, off::FLAGS, 0);
        i.i_block_mut().fill(0);
        i
    }

    /// A new symbolic link whose target (shorter than [`I_BLOCK`]) is kept in the inode itself,
    /// in place of the extent tree.
    pub fn new_fast_symlink(target: &[u8], now: Time, generation: u32) -> Self {
        let mut i = Self::new(S_IFLNK | 0o777, now, generation);
        set_le32(&mut i.raw, off::FLAGS, 0);
        let area = i.i_block_mut();
        area.fill(0);
        area[..target.len()].copy_from_slice(target);
        i.set_size(target.len() as u64);
        i
    }

    pub fn mode(&self) -> u16 {
        le16(&self.raw, off::MODE)
    }

    /// Sets the permission bits (the low 12); the file's kind stays.
    pub fn set_permissions(&mut self, mode: u16) {
        let kind = self.mode() & S_IFMT;
        set_le16(&mut self.raw, off::MODE, kind | mode & !S_IFMT);
    }

    pub fn uid(&self) -> u32 {
        le16(&self.raw, off::UID_LO) as u32 | (le16(&self.raw, off::UID_HI) as u32) << 16
    }

    pub fn set_uid(&mut self, id: u32) {
        set_le16(&mut self.raw, off::UID_LO, id as u16);
        set_le16(&mut self.raw, off::UID_HI, (id >> 16) as u16);
    }

    pub fn gid(&self) -> u32 {
        le16(&self.raw, off::GID_LO) as u32 | (le16(&self.raw, off::GID_HI) as u32) << 16
    }

    pub fn set_gid(&mut self, id: u32) {
        set_le16(&mut self.raw, off::GID_LO, id as u16);
        set_le16(&mut self.raw, off::GID_HI, (id >> 16) as u16);
    }

    pub fn is_dir(&self) -> bool {
        self.mode() & S_IFMT == S_IFDIR
    }

    pub fn is_file(&self) -> bool {
        self.mode() & S_IFMT == S_IFREG
    }

    pub fn is_symlink(&self) -> bool {
        self.mode() & S_IFMT == S_IFLNK
    }

    /// Whether this is a symbolic link with its target in the inode: as Linux decides it, one
    /// that holds no blocks (an extended attribute block aside).
    pub fn is_fast_symlink(&self) -> bool {
        let ea = if le32(&self.raw, off::FILE_ACL_LO) != 0 { crate::BLOCK_SIZE as u64 / 512 } else { 0 };
        self.is_symlink() && self.sectors() == ea
    }

    /// Whether `i_block` maps blocks (not for a fast symbolic link, a device node, a socket...).
    pub fn maps_blocks(&self) -> bool {
        self.is_file() || self.is_dir() || self.is_symlink() && !self.is_fast_symlink()
    }

    pub fn size(&self) -> u64 {
        le32(&self.raw, off::SIZE_LO) as u64 | (le32(&self.raw, off::SIZE_HI) as u64) << 32
    }

    pub fn set_size(&mut self, size: u64) {
        set_le32(&mut self.raw, off::SIZE_LO, size as u32);
        set_le32(&mut self.raw, off::SIZE_HI, (size >> 32) as u32);
    }

    pub fn links(&self) -> u16 {
        le16(&self.raw, off::LINKS)
    }

    pub fn set_links(&mut self, n: u16) {
        set_le16(&mut self.raw, off::LINKS, n)
    }

    /// `i_blocks`: 512-byte sectors held (data and extent tree blocks).
    pub fn sectors(&self) -> u64 {
        le32(&self.raw, off::BLOCKS_LO) as u64 | (le16(&self.raw, off::BLOCKS_HI) as u64) << 32
    }

    pub fn add_blocks(&mut self, blocks: i64) {
        let s = (self.sectors() as i64 + blocks * 8) as u64;
        set_le32(&mut self.raw, off::BLOCKS_LO, s as u32);
        set_le16(&mut self.raw, off::BLOCKS_HI, (s >> 32) as u16);
    }

    pub fn flags(&self) -> u32 {
        le32(&self.raw, off::FLAGS)
    }

    pub fn generation(&self) -> u32 {
        le32(&self.raw, off::GENERATION)
    }

    pub fn mtime(&self) -> u32 {
        le32(&self.raw, off::MTIME)
    }

    fn time(&self, (low, extra): TimeAt) -> Time {
        let extra = le32(&self.raw, extra);
        // Two bits more than 32 for the seconds, over the signed low half.
        let seconds = le32(&self.raw, low) as i32 as i64 + ((extra as i64 & 3) << 32);
        Time { seconds, nanos: extra >> 2 }
    }

    fn set_time(&mut self, (low, extra): TimeAt, t: Time) {
        // What fits: 1901 to 2446.
        let seconds = t.seconds.clamp(i32::MIN as i64, i32::MAX as i64 + (3 << 32));
        let epoch = ((seconds - seconds as i32 as i64) >> 32) as u32;
        set_le32(&mut self.raw, low, seconds as u32);
        set_le32(&mut self.raw, extra, epoch | t.nanos.min(999_999_999) << 2);
    }

    pub fn accessed(&self) -> Time {
        self.time(ACCESSED)
    }

    pub fn set_accessed(&mut self, t: Time) {
        self.set_time(ACCESSED, t)
    }

    pub fn modified(&self) -> Time {
        self.time(MODIFIED)
    }

    pub fn set_modified(&mut self, t: Time) {
        self.set_time(MODIFIED, t)
    }

    pub fn changed(&self) -> Time {
        self.time(CHANGED)
    }

    /// Marks a change of contents: mtime and ctime.
    pub fn touch(&mut self, now: Time) {
        self.set_time(MODIFIED, now);
        self.set_time(CHANGED, now);
    }

    /// Marks a change of the inode only (its link count, its mode): ctime.
    pub fn touch_ctime(&mut self, now: Time) {
        self.set_time(CHANGED, now);
    }

    /// When it was deleted; of an orphan (no names, but in use) the next one in their list.
    pub fn dtime(&self) -> u32 {
        le32(&self.raw, off::DTIME)
    }

    pub fn set_dtime(&mut self, now: u32) {
        set_le32(&mut self.raw, off::DTIME, now)
    }

    pub fn i_block(&self) -> &[u8] {
        &self.raw[I_BLOCK]
    }

    pub fn i_block_mut(&mut self) -> &mut [u8] {
        &mut self.raw[I_BLOCK]
    }

    /// The checksum seed of the blocks this inode owns (extent tree, directory blocks).
    pub fn seed(fs_seed: u32, ino: u32, generation: u32) -> u32 {
        let c = crc32c(fs_seed, &ino.to_le_bytes());
        crc32c(c, &generation.to_le_bytes())
    }

    fn checksum(&self, fs_seed: u32, ino: u32) -> u32 {
        let mut copy = self.raw;
        set_le16(&mut copy, off::CHECKSUM_LO, 0);
        set_le16(&mut copy, off::CHECKSUM_HI, 0);
        crc32c(Self::seed(fs_seed, ino, self.generation()), &copy)
    }

    pub fn set_checksum(&mut self, fs_seed: u32, ino: u32) {
        let c = self.checksum(fs_seed, ino);
        set_le16(&mut self.raw, off::CHECKSUM_LO, c as u16);
        set_le16(&mut self.raw, off::CHECKSUM_HI, (c >> 16) as u16);
    }

    pub fn checksum_ok(&self, fs_seed: u32, ino: u32) -> bool {
        let c = self.checksum(fs_seed, ino);
        le16(&self.raw, off::CHECKSUM_LO) == c as u16 && le16(&self.raw, off::CHECKSUM_HI) == (c >> 16) as u16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_and_owners() {
        let mut i = Inode::new(S_IFREG | 0o644, Time::default(), 1);
        for (seconds, nanos) in [(0, 0), (1_763_000_000, 999_999_999), (-1, 5), (1 << 31, 1), (1 << 32, 0), (i32::MAX as i64 + (3 << 32), 7), (i32::MIN as i64, 0)] {
            let t = Time { seconds, nanos };
            i.set_modified(t);
            assert_eq!(i.modified(), t);
        }
        i.set_uid(0x12345);
        i.set_gid(0x67890);
        i.set_permissions(0o4711);
        assert_eq!((i.uid(), i.gid(), i.mode()), (0x12345, 0x67890, S_IFREG | 0o4711));
    }
}
