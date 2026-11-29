//! Mapa de bloques de un archivo: árbol de extents (ext4) o bloques indirectos (ext2/3).

use blocksmith_io::endian::{le_u16, le_u32};

use crate::checksum::crc32c;

pub const EXTENT_MAGIC: u16 = 0xF30A;

/// Tramo de datos: bloques lógicos `logical..logical+len` en `physical..`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub logical: u64,
    pub physical: u64,
    pub len: u32,
    /// Extent sin inicializar (se lee como ceros).
    pub uninit: bool,
}

/// Mapa de un archivo: tramos de datos, bloques de metadatos (nodos del árbol o
/// bloques indirectos) y problemas encontrados al recorrerlo.
#[derive(Debug, Default, Clone)]
pub struct FileMap {
    pub runs: Vec<Run>,
    pub meta: Vec<u64>,
    pub problems: Vec<String>,
}

impl FileMap {
    pub fn data_blocks(&self) -> u64 {
        self.runs.iter().map(|r| r.len as u64).sum()
    }
}

/// Lector de bloques que usa el recorrido (para no depender del volumen).
pub trait BlockSource {
    fn block_size(&self) -> usize;
    fn total_blocks(&self) -> u64;
    fn read_block(&self, n: u64) -> Option<Vec<u8>>;
}

struct Ctx<'a, S: BlockSource> {
    src: &'a S,
    /// Semilla del inodo para las sumas de los nodos (None sin metadata_csum).
    csum_seed: Option<u32>,
    map: FileMap,
}

fn header(b: &[u8]) -> Option<(u16, u16, u16)> {
    (le_u16(b, 0) == EXTENT_MAGIC).then(|| (le_u16(b, 2), le_u16(b, 4), le_u16(b, 6)))
}

impl<S: BlockSource> Ctx<'_, S> {
    fn node(&mut self, b: &[u8], depth_expected: Option<u16>, level: u32) {
        let Some((entries, max, depth)) = header(b) else {
            self.map.problems.push("nodo del árbol de extents sin firma".into());
            return;
        };
        if depth_expected.is_some_and(|d| d != depth) || level > 5 {
            self.map.problems.push(format!("profundidad del árbol de extents incoherente ({depth})"));
            return;
        }
        if entries > max || 12 + 12 * entries as usize > b.len() {
            self.map.problems.push(format!("nodo con {entries} entradas y capacidad para {max}"));
            return;
        }
        let total = self.src.total_blocks();
        let mut last_logical: Option<u64> = None;
        for i in 0..entries as usize {
            let e = &b[12 + 12 * i..24 + 12 * i];
            let logical = le_u32(e, 0) as u64;
            if last_logical.is_some_and(|l| logical <= l) {
                self.map.problems.push(format!("entradas del árbol de extents desordenadas (bloque lógico {logical})"));
            }
            last_logical = Some(logical);
            if depth == 0 {
                let raw_len = le_u16(e, 4);
                let (len, uninit) = if raw_len > 32768 { (raw_len - 32768, true) } else { (raw_len, false) };
                let physical = (le_u16(e, 6) as u64) << 32 | le_u32(e, 8) as u64;
                if len == 0 || physical + len as u64 > total {
                    self.map.problems.push(format!("extent {physical}+{len} fuera del volumen"));
                    continue;
                }
                self.map.runs.push(Run { logical, physical, len: len as u32, uninit });
            } else {
                let leaf = (le_u16(e, 8) as u64) << 32 | le_u32(e, 4) as u64;
                if leaf == 0 || leaf >= total {
                    self.map.problems.push(format!("nodo del árbol de extents fuera del volumen ({leaf})"));
                    continue;
                }
                let Some(child) = self.src.read_block(leaf) else {
                    self.map.problems.push(format!("no se pudo leer el bloque {leaf}"));
                    continue;
                };
                self.map.meta.push(leaf);
                if let Some(seed) = self.csum_seed {
                    let cmax = le_u16(&child, 4) as usize;
                    let tail = 12 + 12 * cmax;
                    if tail + 4 <= child.len() && crc32c(seed, &child[..tail]) != le_u32(&child, tail) {
                        self.map.problems.push(format!("suma de comprobación incorrecta en el nodo de extents {leaf}"));
                    }
                }
                self.node(&child, Some(depth - 1), level + 1);
            }
        }
    }
}

/// Recorre el árbol de extents cuya raíz está en `i_block`.
pub fn extent_map<S: BlockSource>(src: &S, i_block: &[u8; 60], csum_seed: Option<u32>) -> FileMap {
    let mut c = Ctx { src, csum_seed, map: FileMap::default() };
    match header(i_block) {
        Some((_, max, depth)) if max <= 4 => c.node(i_block, Some(depth), 0),
        Some(_) => c.map.problems.push("raíz del árbol de extents con capacidad imposible".into()),
        None => c.map.problems.push("el inodo usa extents pero la raíz no tiene firma".into()),
    }
    c.map
}

/// Recorre los bloques directos e indirectos (simples, dobles y triples).
pub fn indirect_map<S: BlockSource>(src: &S, i_block: &[u8; 60]) -> FileMap {
    let mut map = FileMap::default();
    let bs = src.block_size() as u64;
    let total = src.total_blocks();
    let per = bs / 4;
    let push = |map: &mut FileMap, logical: u64, physical: u64| {
        if let Some(r) = map.runs.last_mut() {
            if r.logical + r.len as u64 == logical && r.physical + r.len as u64 == physical {
                r.len += 1;
                return;
            }
        }
        map.runs.push(Run { logical, physical, len: 1, uninit: false });
    };
    for i in 0..12u64 {
        let p = le_u32(i_block, 4 * i as usize) as u64;
        if p == 0 {
            continue;
        }
        if p >= total {
            map.problems.push(format!("bloque directo {p} fuera del volumen"));
        } else {
            push(&mut map, i, p);
        }
    }
    // (puntero, nivel, primer bloque lógico que cubre)
    let mut stack: Vec<(u64, u32, u64)> = Vec::new();
    let mut start = 12u64;
    for level in 1..=3u32 {
        let p = le_u32(i_block, 4 * (11 + level as usize)) as u64;
        if p != 0 {
            stack.push((p, level, start));
        }
        start += per.pow(level);
    }
    while let Some((p, level, first)) = stack.pop() {
        if p >= total {
            map.problems.push(format!("bloque indirecto {p} fuera del volumen"));
            continue;
        }
        let Some(b) = src.read_block(p) else { continue };
        map.meta.push(p);
        for i in 0..per {
            let q = le_u32(&b, 4 * i as usize) as u64;
            if q == 0 {
                continue;
            }
            let span = per.pow(level - 1);
            if level == 1 {
                if q >= total {
                    map.problems.push(format!("bloque {q} fuera del volumen"));
                } else {
                    push(&mut map, first + i, q);
                }
            } else {
                stack.push((q, level - 1, first + i * span));
            }
        }
    }
    map.runs.sort_by_key(|r| r.logical);
    map
}
