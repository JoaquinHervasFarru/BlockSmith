//! Índices de NTFS (los de carpeta se llaman `$I30`): una raíz residente
//! ($INDEX_ROOT) y, si no cabe, bloques `INDX` ($INDEX_ALLOCATION) que forman un árbol B.

use blocksmith_io::endian::{le_u16, le_u32, le_u64};

pub mod entry_flags {
    pub const SUBNODE: u16 = 0x01;
    pub const LAST: u16 = 0x02;
}

/// Bandera de la cabecera de nodo: tiene hijos (índice «grande»).
pub const NODE_HAS_CHILDREN: u8 = 0x01;

#[derive(Debug, Clone)]
pub struct IndexEntry {
    pub reference: u64,
    pub flags: u16,
    pub key: Vec<u8>,
    pub child_vcn: Option<u64>,
    /// Offset de la entrada dentro del búfer del nodo y su longitud.
    pub offset: usize,
    pub length: usize,
}

impl IndexEntry {
    pub fn is_last(&self) -> bool {
        self.flags & entry_flags::LAST != 0
    }
}

#[derive(Debug, Clone)]
pub struct Node {
    pub flags: u8,
    pub entries: Vec<IndexEntry>,
    /// Bytes usados y asignados del nodo, según su cabecera.
    pub used: u32,
    pub allocated: u32,
}

/// Lee las entradas de un nodo cuya cabecera empieza en `h`.
pub fn parse_node(b: &[u8], h: usize) -> Result<Node, String> {
    if h + 16 > b.len() {
        return Err("cabecera de nodo fuera del bloque".into());
    }
    let (first, used, allocated) = (le_u32(b, h) as usize, le_u32(b, h + 4), le_u32(b, h + 8));
    let flags = b[h + 12];
    let end = h + used as usize;
    if first < 16 || used < first as u32 || end > b.len() || used > allocated {
        return Err(format!("cabecera de nodo imposible (inicio {first}, usado {used}, asignado {allocated})"));
    }
    let mut entries = Vec::new();
    let mut p = h + first;
    loop {
        if p + 16 > end {
            return Err("el nodo termina sin la entrada final".into());
        }
        let (len, key_len, fl) = (le_u16(b, p + 8) as usize, le_u16(b, p + 10) as usize, le_u16(b, p + 12));
        let sub = fl & entry_flags::SUBNODE != 0;
        let min = 16 + if sub { 8 } else { 0 };
        if len < min || len % 8 != 0 || p + len > end || 16 + key_len > len - if sub { 8 } else { 0 } {
            return Err(format!("entrada de índice con longitud imposible ({len}) en el byte {p}"));
        }
        let e = IndexEntry {
            reference: le_u64(b, p),
            flags: fl,
            key: b[p + 16..p + 16 + key_len].to_vec(),
            child_vcn: sub.then(|| le_u64(b, p + len - 8)),
            offset: p,
            length: len,
        };
        let last = e.is_last();
        entries.push(e);
        if last {
            break;
        }
        p += len;
    }
    Ok(Node { flags, entries, used, allocated })
}

/// Datos de la raíz del índice.
#[derive(Debug, Clone)]
pub struct Root {
    pub indexed_type: u32,
    pub collation: u32,
    pub block_size: u32,
    pub node: Node,
}

pub fn parse_root(v: &[u8]) -> Result<Root, String> {
    if v.len() < 0x20 {
        return Err("raíz del índice demasiado corta".into());
    }
    Ok(Root {
        indexed_type: le_u32(v, 0),
        collation: le_u32(v, 4),
        block_size: le_u32(v, 8),
        node: parse_node(v, 0x10)?,
    })
}

/// Bloque `INDX` ya corregido: su VCN y su nodo (cabecera en 0x18).
pub fn parse_block(b: &[u8]) -> Result<(u64, Node), String> {
    if b.len() < 0x28 || &b[..4] != b"INDX" {
        return Err("bloque de índice sin la firma INDX".into());
    }
    Ok((le_u64(b, 0x10), parse_node(b, 0x18)?))
}
