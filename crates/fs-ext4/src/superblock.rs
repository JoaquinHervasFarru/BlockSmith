//! Superbloque de ext2/3/4 (documentación del kernel Linux: «ext4 Data Structures
//! and Algorithms»). Siempre en el byte 1024 del volumen; copias de seguridad al
//! principio de algunos grupos.

use blocksmith_io::endian::{le_u16, le_u32};

use crate::checksum::crc32c;

pub const OFFSET: u64 = 1024;
pub const SIZE: usize = 1024;
pub const MAGIC: u16 = 0xEF53;

pub mod compat {
    pub const HAS_JOURNAL: u32 = 0x4;
    pub const EXT_ATTR: u32 = 0x8;
    pub const RESIZE_INODE: u32 = 0x10;
    pub const DIR_INDEX: u32 = 0x20;
    pub const SPARSE_SUPER2: u32 = 0x200;
}

pub mod incompat {
    pub const FILETYPE: u32 = 0x2;
    pub const RECOVER: u32 = 0x4;
    pub const JOURNAL_DEV: u32 = 0x8;
    pub const META_BG: u32 = 0x10;
    pub const EXTENTS: u32 = 0x40;
    pub const BIT64: u32 = 0x80;
    pub const MMP: u32 = 0x100;
    pub const FLEX_BG: u32 = 0x200;
    pub const EA_INODE: u32 = 0x400;
    pub const DIRDATA: u32 = 0x1000;
    pub const CSUM_SEED: u32 = 0x2000;
    pub const LARGEDIR: u32 = 0x4000;
    pub const INLINE_DATA: u32 = 0x8000;
    pub const ENCRYPT: u32 = 0x10000;
    pub const CASEFOLD: u32 = 0x20000;
    /// Funciones que BlockSmith entiende.
    pub const SUPPORTED: u32 = FILETYPE
        | RECOVER
        | META_BG
        | EXTENTS
        | BIT64
        | MMP
        | FLEX_BG
        | CSUM_SEED
        | LARGEDIR
        | INLINE_DATA
        | ENCRYPT
        | EA_INODE
        | CASEFOLD;
}

pub mod ro_compat {
    pub const SPARSE_SUPER: u32 = 0x1;
    pub const LARGE_FILE: u32 = 0x2;
    pub const HUGE_FILE: u32 = 0x8;
    pub const GDT_CSUM: u32 = 0x10;
    pub const DIR_NLINK: u32 = 0x20;
    pub const EXTRA_ISIZE: u32 = 0x40;
    pub const QUOTA: u32 = 0x100;
    pub const BIGALLOC: u32 = 0x200;
    pub const METADATA_CSUM: u32 = 0x400;
}

#[derive(Debug, Clone)]
pub struct Superblock {
    pub inodes_count: u32,
    pub blocks_count: u64,
    pub free_blocks: u64,
    pub free_inodes: u32,
    pub first_data_block: u32,
    pub block_size: u32,
    pub blocks_per_group: u32,
    pub inodes_per_group: u32,
    pub state: u16,
    pub rev_level: u32,
    pub first_ino: u32,
    pub inode_size: u16,
    pub feature_compat: u32,
    pub feature_incompat: u32,
    pub feature_ro_compat: u32,
    pub uuid: [u8; 16],
    pub volume_name: String,
    pub reserved_gdt_blocks: u16,
    pub journal_inum: u32,
    pub last_orphan: u32,
    pub hash_seed: [u32; 4],
    pub def_hash_version: u8,
    pub desc_size: u16,
    pub first_meta_bg: u32,
    pub flags: u32,
    pub backup_bgs: [u32; 2],
    pub checksum_seed: u32,
    pub checksum: u32,
    /// Bytes originales, para comprobar la suma y reescribirlo.
    pub raw: Vec<u8>,
}

impl Superblock {
    pub fn parse(b: &[u8]) -> Option<Self> {
        if b.len() < SIZE || le_u16(b, 0x38) != MAGIC {
            return None;
        }
        let log = le_u32(b, 0x18);
        if log > 6 {
            return None;
        }
        let incompat = le_u32(b, 0x60);
        let bit64 = incompat & incompat::BIT64 != 0;
        let hi = |o: usize| if bit64 { (le_u32(b, o) as u64) << 32 } else { 0 };
        let name_end = b[0x78..0x88].iter().position(|c| *c == 0).unwrap_or(16);
        let rev = le_u32(b, 0x4C);
        Some(Self {
            inodes_count: le_u32(b, 0x0),
            blocks_count: le_u32(b, 0x4) as u64 | hi(0x150),
            free_blocks: le_u32(b, 0xC) as u64 | hi(0x158),
            free_inodes: le_u32(b, 0x10),
            first_data_block: le_u32(b, 0x14),
            block_size: 1024 << log,
            blocks_per_group: le_u32(b, 0x20),
            inodes_per_group: le_u32(b, 0x28),
            state: le_u16(b, 0x3A),
            rev_level: rev,
            first_ino: if rev == 0 { 11 } else { le_u32(b, 0x54) },
            inode_size: if rev == 0 { 128 } else { le_u16(b, 0x58) },
            feature_compat: le_u32(b, 0x5C),
            feature_incompat: incompat,
            feature_ro_compat: le_u32(b, 0x64),
            uuid: b[0x68..0x78].try_into().expect("16 bytes"),
            volume_name: String::from_utf8_lossy(&b[0x78..0x78 + name_end]).to_string(),
            reserved_gdt_blocks: le_u16(b, 0xCE),
            journal_inum: le_u32(b, 0xE0),
            last_orphan: le_u32(b, 0xE8),
            hash_seed: std::array::from_fn(|i| le_u32(b, 0xEC + 4 * i)),
            def_hash_version: b[0xFC],
            desc_size: if bit64 { le_u16(b, 0xFE).max(32) } else { 32 },
            first_meta_bg: le_u32(b, 0x104),
            flags: le_u32(b, 0x160),
            backup_bgs: [le_u32(b, 0x24C), le_u32(b, 0x250)],
            checksum_seed: le_u32(b, 0x270),
            checksum: le_u32(b, 0x3FC),
            raw: b[..SIZE].to_vec(),
        })
    }

    pub fn has_compat(&self, f: u32) -> bool {
        self.feature_compat & f != 0
    }
    pub fn has_incompat(&self, f: u32) -> bool {
        self.feature_incompat & f != 0
    }
    pub fn has_ro_compat(&self, f: u32) -> bool {
        self.feature_ro_compat & f != 0
    }
    pub fn metadata_csum(&self) -> bool {
        self.has_ro_compat(ro_compat::METADATA_CSUM)
    }

    pub fn group_count(&self) -> u32 {
        ((self.blocks_count - self.first_data_block as u64).div_ceil(self.blocks_per_group as u64)) as u32
    }

    /// Semilla de las sumas de metadatos: crc32c(~0, UUID) o la guardada.
    pub fn csum_seed(&self) -> u32 {
        if self.has_incompat(incompat::CSUM_SEED) {
            self.checksum_seed
        } else {
            crc32c(!0, &self.uuid)
        }
    }

    /// Suma esperada del superbloque.
    pub fn expected_checksum(&self) -> u32 {
        crc32c(!0, &self.raw[..0x3FC])
    }

    /// ¿Tiene este grupo copia del superbloque y de los descriptores?
    pub fn group_has_super(&self, g: u32) -> bool {
        if g == 0 {
            return true;
        }
        if self.has_compat(compat::SPARSE_SUPER2) {
            return g == self.backup_bgs[0] || g == self.backup_bgs[1];
        }
        if !self.has_ro_compat(ro_compat::SPARSE_SUPER) || g == 1 {
            return true;
        }
        let pow = |mut n: u32, b: u32| {
            while n.is_multiple_of(b) {
                n /= b;
            }
            n == 1
        };
        pow(g, 3) || pow(g, 5) || pow(g, 7)
    }

    /// Bytes del superbloque con contadores y suma actualizados.
    pub fn with_counts(&self, free_blocks: u64, free_inodes: u32, clean: bool) -> Vec<u8> {
        let mut b = self.raw.clone();
        b[0xC..0x10].copy_from_slice(&(free_blocks as u32).to_le_bytes());
        if self.has_incompat(incompat::BIT64) {
            b[0x158..0x15C].copy_from_slice(&((free_blocks >> 32) as u32).to_le_bytes());
        }
        b[0x10..0x14].copy_from_slice(&free_inodes.to_le_bytes());
        if clean {
            // Sin errores registrados (bit 2) y desmontado limpiamente (bit 1).
            let state = (self.state & !0x2) | 0x1;
            b[0x3A..0x3C].copy_from_slice(&state.to_le_bytes());
        }
        if self.metadata_csum() {
            let c = crc32c(!0, &b[..0x3FC]);
            b[0x3FC..0x400].copy_from_slice(&c.to_le_bytes());
        }
        b
    }
}
