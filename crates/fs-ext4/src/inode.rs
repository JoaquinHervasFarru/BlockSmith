//! Inodos de ext4.

use blocksmith_io::endian::{le_u16, le_u32};

use crate::checksum::crc32c;

pub mod mode {
    pub const MASK: u16 = 0xF000;
    pub const FIFO: u16 = 0x1000;
    pub const CHR: u16 = 0x2000;
    pub const DIR: u16 = 0x4000;
    pub const BLK: u16 = 0x6000;
    pub const REG: u16 = 0x8000;
    pub const LNK: u16 = 0xA000;
    pub const SOCK: u16 = 0xC000;
}

pub mod flags {
    pub const INDEX: u32 = 0x1000;
    pub const HUGE_FILE: u32 = 0x40000;
    pub const EXTENTS: u32 = 0x80000;
    pub const EA_INODE: u32 = 0x200000;
    pub const INLINE_DATA: u32 = 0x1000_0000;
    pub const ENCRYPT: u32 = 0x800;
    /// Carpeta que no distingue mayúsculas: su hash se calcula sobre el nombre normalizado.
    pub const CASEFOLD: u32 = 0x4000_0000;
}

/// Inodos reservados.
pub mod ino {
    pub const BAD_BLOCKS: u32 = 1;
    pub const ROOT: u32 = 2;
    pub const RESIZE: u32 = 7;
    pub const JOURNAL: u32 = 8;
}

/// Tipo de archivo del campo `file_type` de las entradas de directorio.
pub fn dirent_type(m: u16) -> u8 {
    match m & mode::MASK {
        mode::REG => 1,
        mode::DIR => 2,
        mode::CHR => 3,
        mode::BLK => 4,
        mode::FIFO => 5,
        mode::SOCK => 6,
        mode::LNK => 7,
        _ => 0,
    }
}

#[derive(Debug, Clone)]
pub struct Inode {
    pub number: u32,
    pub mode: u16,
    pub size: u64,
    pub links: u16,
    pub dtime: u32,
    pub flags: u32,
    pub blocks: u64,
    pub generation: u32,
    pub file_acl: u64,
    pub block: [u8; 60],
    pub extra_isize: u16,
    pub mtime: u32,
    pub raw: Vec<u8>,
}

impl Inode {
    pub fn parse(number: u32, raw: &[u8]) -> Self {
        let extra = if raw.len() > 128 { le_u16(raw, 0x80) } else { 0 };
        Self {
            number,
            mode: le_u16(raw, 0x0),
            size: le_u32(raw, 0x4) as u64 | (le_u32(raw, 0x6C) as u64) << 32,
            links: le_u16(raw, 0x1A),
            dtime: le_u32(raw, 0x14),
            flags: le_u32(raw, 0x20),
            blocks: le_u32(raw, 0x1C) as u64 | (le_u16(raw, 0x74) as u64) << 32,
            generation: le_u32(raw, 0x64),
            file_acl: le_u32(raw, 0x68) as u64 | (le_u16(raw, 0x76) as u64) << 32,
            block: raw[0x28..0x64].try_into().expect("60 bytes"),
            extra_isize: extra,
            mtime: le_u32(raw, 0x10),
            raw: raw.to_vec(),
        }
    }

    pub fn kind(&self) -> u16 {
        self.mode & mode::MASK
    }
    pub fn is_dir(&self) -> bool {
        self.kind() == mode::DIR
    }
    pub fn is_reg(&self) -> bool {
        self.kind() == mode::REG
    }
    pub fn is_symlink(&self) -> bool {
        self.kind() == mode::LNK
    }
    pub fn has_flag(&self, f: u32) -> bool {
        self.flags & f != 0
    }

    /// En uso según el propio inodo (como e2fsck: con enlaces y sin fecha de borrado).
    pub fn in_use(&self) -> bool {
        self.links > 0 && self.dtime == 0 && self.mode != 0
    }

    /// Enlace simbólico corto: el destino cabe en `i_block` y no hay bloques de datos.
    pub fn is_fast_symlink(&self) -> bool {
        self.is_symlink() && !self.has_flag(flags::INLINE_DATA) && self.size < 60 && !self.has_flag(flags::EXTENTS) && {
            // Sin bloques asignados (descontando el bloque de atributos extendidos).
            self.blocks == 0 || (self.file_acl != 0 && self.blocks <= 8 * 8)
        }
    }

    /// ¿Tiene bloques de datos que recorrer?
    pub fn has_data_blocks(&self) -> bool {
        !matches!(self.kind(), mode::CHR | mode::BLK | mode::FIFO | mode::SOCK)
            && !self.has_flag(flags::INLINE_DATA)
            && !self.is_fast_symlink()
    }

    /// Semilla de las sumas que dependen del inodo (extents, directorios).
    pub fn csum_seed(&self, fs_seed: u32) -> u32 {
        let c = crc32c(fs_seed, &self.number.to_le_bytes());
        crc32c(c, &self.generation.to_le_bytes())
    }

    fn has_csum_hi(&self) -> bool {
        self.raw.len() > 128 && self.extra_isize >= 4
    }

    /// Suma esperada del inodo (metadata_csum).
    pub fn expected_checksum(&self, fs_seed: u32) -> u32 {
        let mut r = self.raw.clone();
        r[0x7C..0x7E].fill(0);
        if self.has_csum_hi() {
            r[0x82..0x84].fill(0);
        }
        crc32c(self.csum_seed(fs_seed), &r)
    }

    pub fn stored_checksum(&self) -> u32 {
        let lo = le_u16(&self.raw, 0x7C) as u32;
        if self.has_csum_hi() {
            lo | (le_u16(&self.raw, 0x82) as u32) << 16
        } else {
            lo
        }
    }

    pub fn checksum_ok(&self, fs_seed: u32) -> bool {
        let e = self.expected_checksum(fs_seed);
        if self.has_csum_hi() {
            e == self.stored_checksum()
        } else {
            e & 0xFFFF == self.stored_checksum()
        }
    }

    /// Bytes del inodo con la suma recalculada.
    pub fn with_checksum(mut raw: Vec<u8>, number: u32, fs_seed: u32) -> Vec<u8> {
        let i = Self::parse(number, &raw);
        let c = i.expected_checksum(fs_seed);
        raw[0x7C..0x7E].copy_from_slice(&(c as u16).to_le_bytes());
        if i.has_csum_hi() {
            raw[0x82..0x84].copy_from_slice(&((c >> 16) as u16).to_le_bytes());
        }
        raw
    }

    /// Atributos extendidos guardados dentro del inodo: (índice, nombre, valor).
    pub fn inline_xattrs(&self) -> Vec<(u8, Vec<u8>, Vec<u8>)> {
        let start = 128 + self.extra_isize as usize;
        let r = &self.raw;
        if self.raw.len() <= 128 || start + 4 > r.len() || le_u32(r, start) != 0xEA02_0000 {
            return vec![];
        }
        let base = start + 4;
        let mut out = Vec::new();
        let mut p = base;
        while p + 16 <= r.len() && le_u32(r, p) != 0 {
            let (nlen, idx) = (r[p] as usize, r[p + 1]);
            let (voff, vsize) = (le_u16(r, p + 2) as usize, le_u32(r, p + 8) as usize);
            if p + 16 + nlen > r.len() {
                break;
            }
            let name = r[p + 16..p + 16 + nlen].to_vec();
            let value = r.get(base + voff..base + voff + vsize).map(|v| v.to_vec()).unwrap_or_default();
            out.push((idx, name, value));
            p += (16 + nlen + 3) & !3;
        }
        out
    }

    /// Datos en línea (inline_data): `i_block` y el atributo «system.data».
    pub fn inline_data(&self) -> Vec<u8> {
        let mut d = self.block.to_vec();
        if let Some((_, _, v)) = self.inline_xattrs().into_iter().find(|(i, n, _)| *i == 7 && n == b"data") {
            d.extend(v);
        }
        d.truncate(self.size as usize);
        d
    }
}
