//! Descriptores de grupo (32 bytes, o 64 con la función 64bit).

use blocksmith_io::endian::{le_u16, le_u32};

use crate::checksum::{crc16, crc32c};
use crate::superblock::{ro_compat, Superblock};

pub mod flags {
    pub const INODE_UNINIT: u16 = 0x1;
    pub const BLOCK_UNINIT: u16 = 0x2;
    pub const INODE_ZEROED: u16 = 0x4;
}

#[derive(Debug, Clone)]
pub struct GroupDesc {
    pub block_bitmap: u64,
    pub inode_bitmap: u64,
    pub inode_table: u64,
    pub free_blocks: u32,
    pub free_inodes: u32,
    pub used_dirs: u32,
    pub flags: u16,
    pub itable_unused: u32,
    pub block_bitmap_csum: u32,
    pub inode_bitmap_csum: u32,
    pub checksum: u16,
    pub raw: Vec<u8>,
}

impl GroupDesc {
    pub fn parse(b: &[u8], size: usize) -> Self {
        let wide = size >= 64;
        let hi32 = |o: usize| if wide { (le_u32(b, o) as u64) << 32 } else { 0 };
        let hi16 = |o: usize| if wide { (le_u16(b, o) as u32) << 16 } else { 0 };
        Self {
            block_bitmap: le_u32(b, 0x0) as u64 | hi32(0x20),
            inode_bitmap: le_u32(b, 0x4) as u64 | hi32(0x24),
            inode_table: le_u32(b, 0x8) as u64 | hi32(0x28),
            free_blocks: le_u16(b, 0xC) as u32 | hi16(0x2C),
            free_inodes: le_u16(b, 0xE) as u32 | hi16(0x2E),
            used_dirs: le_u16(b, 0x10) as u32 | hi16(0x30),
            flags: le_u16(b, 0x12),
            itable_unused: le_u16(b, 0x1C) as u32 | hi16(0x32),
            block_bitmap_csum: le_u16(b, 0x18) as u32 | hi16(0x38),
            inode_bitmap_csum: le_u16(b, 0x1A) as u32 | hi16(0x3A),
            checksum: le_u16(b, 0x1E),
            raw: b[..size].to_vec(),
        }
    }

    /// Suma esperada del descriptor del grupo `g` (metadata_csum o gdt_csum).
    pub fn expected_checksum(sb: &Superblock, g: u32, raw: &[u8]) -> Option<u16> {
        let mut d = raw.to_vec();
        d[0x1E..0x20].fill(0);
        if sb.metadata_csum() {
            let c = crc32c(sb.csum_seed(), &g.to_le_bytes());
            Some((crc32c(c, &d) & 0xFFFF) as u16)
        } else if sb.has_ro_compat(ro_compat::GDT_CSUM) {
            let mut c = crc16(!0, &sb.uuid);
            c = crc16(c, &g.to_le_bytes());
            c = crc16(c, &d[..0x1E]);
            if d.len() > 0x20 {
                c = crc16(c, &d[0x20..]);
            }
            Some(c)
        } else {
            None
        }
    }

    /// Bytes del descriptor con contadores, sumas de bitmaps y suma propia actualizados.
    #[allow(clippy::too_many_arguments)]
    pub fn updated(
        &self,
        sb: &Superblock,
        g: u32,
        free_blocks: u32,
        free_inodes: u32,
        used_dirs: u32,
        flags: u16,
        block_bitmap_csum: Option<u32>,
        inode_bitmap_csum: Option<u32>,
    ) -> Vec<u8> {
        let mut b = self.raw.clone();
        let wide = b.len() >= 64;
        let put16 = |b: &mut Vec<u8>, lo: usize, hi: usize, v: u32| {
            b[lo..lo + 2].copy_from_slice(&(v as u16).to_le_bytes());
            if wide {
                b[hi..hi + 2].copy_from_slice(&((v >> 16) as u16).to_le_bytes());
            }
        };
        put16(&mut b, 0xC, 0x2C, free_blocks);
        put16(&mut b, 0xE, 0x2E, free_inodes);
        put16(&mut b, 0x10, 0x30, used_dirs);
        b[0x12..0x14].copy_from_slice(&flags.to_le_bytes());
        if let Some(c) = block_bitmap_csum {
            put16(&mut b, 0x18, 0x38, c);
        }
        if let Some(c) = inode_bitmap_csum {
            put16(&mut b, 0x1A, 0x3A, c);
        }
        if let Some(c) = Self::expected_checksum(sb, g, &b) {
            b[0x1E..0x20].copy_from_slice(&c.to_le_bytes());
        }
        b
    }
}
