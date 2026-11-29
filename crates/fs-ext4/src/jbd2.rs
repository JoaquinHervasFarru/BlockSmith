//! Journal jbd2 (big endian): solo lo necesario para saber si hay transacciones
//! pendientes de aplicar.

use blocksmith_io::endian::be_u32;

pub const MAGIC: u32 = 0xC03B_3998;

#[derive(Debug, Clone)]
pub struct JournalSuper {
    pub block_size: u32,
    pub max_len: u32,
    pub first: u32,
    pub sequence: u32,
    /// Primer bloque del registro pendiente; 0 si el journal está vacío.
    pub start: u32,
    pub errno: i32,
}

pub fn parse(b: &[u8]) -> Option<JournalSuper> {
    if b.len() < 0x24 || be_u32(b, 0) != MAGIC || !matches!(be_u32(b, 4), 3 | 4) {
        return None;
    }
    Some(JournalSuper {
        block_size: be_u32(b, 0xC),
        max_len: be_u32(b, 0x10),
        first: be_u32(b, 0x14),
        sequence: be_u32(b, 0x18),
        start: be_u32(b, 0x1C),
        errno: be_u32(b, 0x20) as i32,
    })
}
