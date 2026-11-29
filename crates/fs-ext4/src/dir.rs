//! Directorios: entradas lineales (`ext4_dir_entry_2`), cola con suma de comprobación
//! (metadata_csum) y raíz/nodos del índice htree.

use blocksmith_io::endian::{le_u16, le_u32};

/// Entrada de directorio leída de un bloque.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub inode: u32,
    pub name: Vec<u8>,
    pub file_type: u8,
    /// Bloque lógico del directorio y offset dentro del bloque.
    pub block: u64,
    pub offset: usize,
    pub rec_len: usize,
}

/// Tamaño de la cola con la suma de un bloque de directorio.
pub const TAIL: usize = 12;
const TAIL_TYPE: u8 = 0xDE;

/// ¿Termina el bloque con la cola de suma de metadata_csum?
pub fn has_tail(b: &[u8]) -> bool {
    let t = b.len() - TAIL;
    le_u32(b, t) == 0 && le_u16(b, t + 4) as usize == TAIL && b[t + 6] == 0 && b[t + 7] == TAIL_TYPE
}

pub fn tail_checksum(b: &[u8]) -> u32 {
    le_u32(b, b.len() - 4)
}

/// Escribe una cola vacía (la suma se calcula después).
pub fn write_tail(b: &mut [u8]) {
    let t = b.len() - TAIL;
    b[t..].fill(0);
    b[t + 4..t + 6].copy_from_slice(&(TAIL as u16).to_le_bytes());
    b[t + 7] = TAIL_TYPE;
}

/// Problema estructural en un bloque de directorio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirBlockError {
    pub offset: usize,
    pub message: String,
}

/// Lee las entradas de un bloque. Se detiene en la primera entrada imposible
/// (rec_len que no cuadra) y la devuelve como error.
pub fn parse_block(b: &[u8], logical: u64, csum_tail: bool) -> (Vec<DirEntry>, Option<DirBlockError>) {
    let end = if csum_tail && has_tail(b) { b.len() - TAIL } else { b.len() };
    let mut out = Vec::new();
    let mut p = 0usize;
    while p < end {
        if p + 8 > end {
            return (out, Some(DirBlockError { offset: p, message: "entrada cortada al final del bloque".into() }));
        }
        let inode = le_u32(b, p);
        let rec_len = le_u16(b, p + 4) as usize;
        let rec_len = if rec_len == 0 || rec_len == 65535 { 65536 } else { rec_len };
        let name_len = b[p + 6] as usize;
        if rec_len < 12 || rec_len % 4 != 0 || p + rec_len > end || 8 + name_len > rec_len {
            return (
                out,
                Some(DirBlockError {
                    offset: p,
                    message: format!("entrada con longitud {rec_len} y nombre de {name_len} bytes en el offset {p}"),
                }),
            );
        }
        if inode != 0 {
            out.push(DirEntry {
                inode,
                name: b[p + 8..p + 8 + name_len].to_vec(),
                file_type: b[p + 7],
                block: logical,
                offset: p,
                rec_len,
            });
        }
        p += rec_len;
    }
    (out, None)
}

/// Longitud mínima de una entrada con un nombre de `n` bytes.
pub fn entry_len(n: usize) -> usize {
    (8 + n + 3) & !3
}

/// Escribe entradas seguidas en un bloque; la última ocupa el resto (hasta la cola si
/// hay suma). Devuelve false si no caben.
pub fn write_block(b: &mut [u8], entries: &[(u32, &[u8], u8)], csum_tail: bool) -> bool {
    let end = if csum_tail { b.len() - TAIL } else { b.len() };
    b.fill(0);
    let need: usize = entries.iter().map(|(_, n, _)| entry_len(n.len())).sum();
    if need > end {
        return false;
    }
    let mut p = 0usize;
    for (i, (ino, name, ft)) in entries.iter().enumerate() {
        let len = if i + 1 == entries.len() { end - p } else { entry_len(name.len()) };
        b[p..p + 4].copy_from_slice(&ino.to_le_bytes());
        b[p + 4..p + 6].copy_from_slice(&(len as u16).to_le_bytes());
        b[p + 6] = name.len() as u8;
        b[p + 7] = *ft;
        b[p + 8..p + 8 + name.len()].copy_from_slice(name);
        p += len;
    }
    if entries.is_empty() {
        b[4..6].copy_from_slice(&(end as u16).to_le_bytes());
    }
    if csum_tail {
        write_tail(b);
    }
    true
}

/// Raíz del índice htree (bloque 0 de un directorio con la marca INDEX).
#[derive(Debug, Clone)]
pub struct DxRoot {
    pub hash_version: u8,
    pub indirect_levels: u8,
    /// (hash mínimo, bloque lógico) de cada entrada de la raíz.
    pub entries: Vec<(u32, u32)>,
    pub limit: u16,
}

pub fn parse_dx_root(b: &[u8]) -> Option<DxRoot> {
    // «.» (12 bytes) y «..» (con rec_len hasta el final del bloque), luego dx_root_info.
    if b.len() < 0x28 || le_u16(b, 4) != 12 {
        return None;
    }
    let info = 0x18;
    let info_len = b[info + 5] as usize;
    if le_u32(b, info) != 0 || info_len != 8 {
        return None;
    }
    let cl = info + info_len;
    let limit = le_u16(b, cl);
    let count = le_u16(b, cl + 2) as usize;
    if count == 0 || count > limit as usize || cl + 8 * count > b.len() {
        return None;
    }
    let mut entries = vec![(0u32, le_u32(b, cl + 4))];
    for i in 1..count {
        entries.push((le_u32(b, cl + 8 * i), le_u32(b, cl + 8 * i + 4)));
    }
    Some(DxRoot { hash_version: b[info + 4], indirect_levels: b[info + 6], entries, limit })
}

/// Entradas de un nodo intermedio del índice (entrada falsa con inodo 0 que ocupa el bloque).
pub fn parse_dx_node(b: &[u8]) -> Option<Vec<(u32, u32)>> {
    if le_u32(b, 0) != 0 || le_u16(b, 4) as usize != b.len() {
        return None;
    }
    let cl = 8;
    let limit = le_u16(b, cl) as usize;
    let count = le_u16(b, cl + 2) as usize;
    if count == 0 || count > limit || cl + 8 * count > b.len() {
        return None;
    }
    let mut out = vec![(0u32, le_u32(b, cl + 4))];
    for i in 1..count {
        out.push((le_u32(b, cl + 8 * i), le_u32(b, cl + 8 * i + 4)));
    }
    Some(out)
}

/// Posición del contador (limit, count) en un bloque del índice htree: 0x20 en la raíz
/// y 8 en los nodos intermedios. `None` si el bloque no es del índice.
pub fn dx_count_offset(b: &[u8]) -> Option<usize> {
    if parse_dx_root(b).is_some() {
        Some(0x18 + b[0x18 + 5] as usize)
    } else if parse_dx_node(b).is_some() {
        Some(8)
    } else {
        None
    }
}

/// Suma de un bloque del índice htree (metadata_csum): cubre las entradas en uso y el
/// campo reservado de la cola `dx_tail`, que está tras `limit` entradas.
pub fn dx_checksum(seed: u32, b: &[u8], count_offset: usize) -> Option<(usize, u32)> {
    let limit = le_u16(b, count_offset) as usize;
    let count = le_u16(b, count_offset + 2) as usize;
    let tail = count_offset + 8 * limit;
    if tail + 8 > b.len() || count > limit {
        return None;
    }
    let c = crate::checksum::crc32c(seed, &b[..count_offset + 8 * count]);
    let c = crate::checksum::crc32c(c, &b[tail..tail + 4]);
    Some((tail + 4, crate::checksum::crc32c(c, &[0u8; 4])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_then_parse_roundtrip() {
        for tail in [false, true] {
            let mut b = vec![0u8; 1024];
            let entries: Vec<(u32, &[u8], u8)> = vec![(2, b".", 2), (2, b"..", 2), (12, b"hola.txt", 1)];
            assert!(write_block(&mut b, &entries, tail));
            assert_eq!(has_tail(&b), tail);
            let (got, err) = parse_block(&b, 0, tail);
            assert!(err.is_none());
            let names: Vec<&[u8]> = got.iter().map(|e| e.name.as_slice()).collect();
            assert_eq!(names, vec![b"." as &[u8], b"..", b"hola.txt"]);
            assert_eq!(got[2].offset + got[2].rec_len, if tail { 1024 - TAIL } else { 1024 });
        }
    }

    #[test]
    fn broken_rec_len_is_reported() {
        let mut b = vec![0u8; 1024];
        write_block(&mut b, &[(2, b".", 2), (2, b"..", 2)], false);
        b[4] = 7;
        let (_, err) = parse_block(&b, 0, false);
        assert!(err.is_some());
    }
}
