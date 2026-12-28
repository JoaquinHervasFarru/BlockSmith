//! Construcción de estructuras NTFS para la reparación: atributos residentes y no
//! residentes, registros de la MFT con su lista de atributos, bloques de índice `INDX`
//! y árboles de índice completos a partir de una lista ordenada de entradas.

use crate::runlist::{encode, Run};

fn align8(n: usize) -> usize {
    (n + 7) & !7
}

fn name_units(name: &str) -> Vec<u8> {
    name.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
}

/// Atributo residente completo (cabecera + nombre + valor).
pub fn resident(kind: u32, name: &str, id: u16, flags: u16, indexed: bool, value: &[u8]) -> Vec<u8> {
    let nm = name_units(name);
    let name_ofs = 0x18;
    let value_ofs = align8(name_ofs + nm.len());
    let len = align8(value_ofs + value.len());
    let mut a = vec![0u8; len];
    a[0..4].copy_from_slice(&kind.to_le_bytes());
    a[4..8].copy_from_slice(&(len as u32).to_le_bytes());
    a[8] = 0;
    a[9] = (nm.len() / 2) as u8;
    a[0x0A..0x0C].copy_from_slice(&(name_ofs as u16).to_le_bytes());
    a[0x0C..0x0E].copy_from_slice(&flags.to_le_bytes());
    a[0x0E..0x10].copy_from_slice(&id.to_le_bytes());
    a[0x10..0x14].copy_from_slice(&(value.len() as u32).to_le_bytes());
    a[0x14..0x16].copy_from_slice(&(value_ofs as u16).to_le_bytes());
    a[0x16] = u8::from(indexed);
    a[name_ofs..name_ofs + nm.len()].copy_from_slice(&nm);
    a[value_ofs..value_ofs + value.len()].copy_from_slice(value);
    a
}

/// Atributo no residente sin comprimir.
#[allow(clippy::too_many_arguments)]
pub fn non_resident(
    kind: u32,
    name: &str,
    id: u16,
    runs: &[Run],
    allocated: u64,
    size: u64,
    initialized: u64,
) -> Vec<u8> {
    let nm = name_units(name);
    let name_ofs = 0x40;
    let mp_ofs = align8(name_ofs + nm.len());
    let mp = encode(runs);
    let len = align8(mp_ofs + mp.len());
    let last_vcn = runs.last().map(|r| r.vcn + r.len).unwrap_or(0).saturating_sub(1);
    let mut a = vec![0u8; len];
    a[0..4].copy_from_slice(&kind.to_le_bytes());
    a[4..8].copy_from_slice(&(len as u32).to_le_bytes());
    a[8] = 1;
    a[9] = (nm.len() / 2) as u8;
    a[0x0A..0x0C].copy_from_slice(&(name_ofs as u16).to_le_bytes());
    a[0x0E..0x10].copy_from_slice(&id.to_le_bytes());
    a[0x10..0x18].copy_from_slice(&0u64.to_le_bytes());
    a[0x18..0x20].copy_from_slice(&last_vcn.to_le_bytes());
    a[0x20..0x22].copy_from_slice(&(mp_ofs as u16).to_le_bytes());
    a[0x28..0x30].copy_from_slice(&allocated.to_le_bytes());
    a[0x30..0x38].copy_from_slice(&size.to_le_bytes());
    a[0x38..0x40].copy_from_slice(&initialized.to_le_bytes());
    a[name_ofs..name_ofs + nm.len()].copy_from_slice(&nm);
    a[mp_ofs..mp_ofs + mp.len()].copy_from_slice(&mp);
    a
}

/// Reescribe un registro (ya sin fixups) con estos atributos, ordenados por tipo y nombre
/// como exige NTFS. `None` si no caben en el registro.
pub fn build_record(old: &[u8], mut attrs: Vec<(u32, String, Vec<u8>)>, next_id: u16) -> Option<Vec<u8>> {
    let first = u16::from_le_bytes([old[0x14], old[0x15]]) as usize;
    attrs.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    let mut b = vec![0u8; old.len()];
    b[..first].copy_from_slice(&old[..first]);
    let mut p = first;
    for (_, _, a) in &attrs {
        if p + a.len() + 8 > b.len() {
            return None;
        }
        b[p..p + a.len()].copy_from_slice(a);
        p += a.len();
    }
    b[p..p + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    let in_use = p + 8;
    b[0x18..0x1C].copy_from_slice(&(in_use as u32).to_le_bytes());
    b[0x28..0x2A].copy_from_slice(&next_id.to_le_bytes());
    Some(b)
}

/// Entrada de índice de carpeta: referencia y valor $FILE_NAME (la clave).
#[derive(Debug, Clone)]
pub struct Key {
    pub reference: u64,
    pub file_name: Vec<u8>,
}

fn entry_len(key: &Key, child: bool) -> usize {
    align8(16 + key.file_name.len()) + if child { 8 } else { 0 }
}

fn last_len(child: bool) -> usize {
    16 + if child { 8 } else { 0 }
}

/// Escribe las entradas de un nodo (cada una con su hijo, si lo hay) y la final.
fn write_entries(out: &mut Vec<u8>, items: &[(Key, Option<u64>)], last_child: Option<u64>) {
    for (k, child) in items {
        let len = entry_len(k, child.is_some());
        let mut e = vec![0u8; len];
        e[0..8].copy_from_slice(&k.reference.to_le_bytes());
        e[8..10].copy_from_slice(&(len as u16).to_le_bytes());
        e[10..12].copy_from_slice(&(k.file_name.len() as u16).to_le_bytes());
        let flags: u16 = if child.is_some() { 1 } else { 0 };
        e[12..14].copy_from_slice(&flags.to_le_bytes());
        e[16..16 + k.file_name.len()].copy_from_slice(&k.file_name);
        if let Some(c) = child {
            e[len - 8..].copy_from_slice(&c.to_le_bytes());
        }
        out.extend(e);
    }
    let len = last_len(last_child.is_some());
    let mut e = vec![0u8; len];
    e[8..10].copy_from_slice(&(len as u16).to_le_bytes());
    let flags: u16 = 2 | if last_child.is_some() { 1 } else { 0 };
    e[12..14].copy_from_slice(&flags.to_le_bytes());
    if let Some(c) = last_child {
        e[len - 8..].copy_from_slice(&c.to_le_bytes());
    }
    out.extend(e);
}

/// Nodo de un árbol ya construido.
#[derive(Debug, Clone)]
pub struct TreeNode {
    pub items: Vec<(Key, Option<u64>)>,
    pub last_child: Option<u64>,
}

/// Árbol de índice: raíz y bloques (el bloque `i` va en el VCN `i * vcn_per_block`).
#[derive(Debug, Clone)]
pub struct Tree {
    pub root: TreeNode,
    pub blocks: Vec<TreeNode>,
}

/// Construye el árbol B de un índice desde las entradas ya ordenadas: las hojas se llenan
/// por orden, cada corte sube una entrada al nivel superior y se repite hasta que lo que
/// queda cabe en la raíz. `block_cap` y `root_cap` son los bytes para entradas de un
/// bloque y de la raíz.
pub fn build_tree(keys: Vec<Key>, block_cap: usize, root_cap: usize, vcn_per_block: u64) -> Option<Tree> {
    let size = |items: &[(Key, Option<u64>)], last_child: bool| -> usize {
        items.iter().map(|(k, c)| entry_len(k, c.is_some())).sum::<usize>() + last_len(last_child)
    };
    let mut blocks: Vec<TreeNode> = Vec::new();
    // Nivel actual: elementos (clave, hijo izquierdo) y el hijo más a la derecha.
    let mut items: Vec<(Key, Option<u64>)> = keys.into_iter().map(|k| (k, None)).collect();
    let mut rightmost: Option<u64> = None;
    for _ in 0..16 {
        let internal = rightmost.is_some();
        if size(&items, internal) <= root_cap {
            return Some(Tree { root: TreeNode { items, last_child: rightmost }, blocks });
        }
        // Repartir en bloques: cada bloque se llena hasta su capacidad; la entrada que
        // sigue a cada bloque sube como separadora.
        let mut up: Vec<(Key, Option<u64>)> = Vec::new();
        let mut cur: Vec<(Key, Option<u64>)> = Vec::new();
        let mut iter = items.into_iter().peekable();
        let mut new_right = None;
        while let Some(it) = iter.next() {
            let would = {
                let mut t = cur.clone();
                t.push(it.clone());
                size(&t, internal)
            };
            if would > block_cap && !cur.is_empty() {
                // `it` sube; el bloque se cierra con su hijo izquierdo como último hijo.
                let vcn = blocks.len() as u64 * vcn_per_block;
                blocks.push(TreeNode { items: std::mem::take(&mut cur), last_child: it.1 });
                up.push((it.0, Some(vcn)));
                continue;
            }
            if would > block_cap {
                return None;
            }
            cur.push(it);
            if iter.peek().is_none() {
                let vcn = blocks.len() as u64 * vcn_per_block;
                blocks.push(TreeNode { items: std::mem::take(&mut cur), last_child: rightmost });
                new_right = Some(vcn);
            }
        }
        if new_right.is_none() {
            // El último elemento subió: el último bloque queda vacío con el hijo derecho.
            let vcn = blocks.len() as u64 * vcn_per_block;
            blocks.push(TreeNode { items: Vec::new(), last_child: rightmost });
            new_right = Some(vcn);
        }
        items = up;
        rightmost = new_right;
    }
    None
}

/// Valor de $INDEX_ROOT: la cabecera de 16 bytes de la raíz original y el nodo nuevo.
pub fn index_root_value(header: &[u8], root: &TreeNode) -> Vec<u8> {
    let mut v = header[..0x10].to_vec();
    let mut entries = Vec::new();
    write_entries(&mut entries, &root.items, root.last_child);
    let len = 0x10 + entries.len();
    let mut h = [0u8; 16];
    h[0..4].copy_from_slice(&0x10u32.to_le_bytes());
    h[4..8].copy_from_slice(&(len as u32).to_le_bytes());
    h[8..12].copy_from_slice(&(len as u32).to_le_bytes());
    h[12] = u8::from(root.last_child.is_some());
    v.extend_from_slice(&h);
    v.extend(entries);
    v
}

/// Bloque `INDX` completo, sin proteger (los fixups se aplican al escribirlo).
pub fn index_block(node: &TreeNode, vcn: u64, block_size: usize) -> Vec<u8> {
    let usa_count = block_size / 512 + 1;
    let usa_ofs = 0x28usize;
    let entries_at = align8(usa_ofs + 2 * usa_count);
    let mut b = vec![0u8; block_size];
    b[0..4].copy_from_slice(b"INDX");
    b[4..6].copy_from_slice(&(usa_ofs as u16).to_le_bytes());
    b[6..8].copy_from_slice(&(usa_count as u16).to_le_bytes());
    b[0x10..0x18].copy_from_slice(&vcn.to_le_bytes());
    let mut entries = Vec::new();
    write_entries(&mut entries, &node.items, node.last_child);
    let first = entries_at - 0x18;
    b[0x18..0x1C].copy_from_slice(&(first as u32).to_le_bytes());
    b[0x1C..0x20].copy_from_slice(&((first + entries.len()) as u32).to_le_bytes());
    b[0x20..0x24].copy_from_slice(&((block_size - 0x18) as u32).to_le_bytes());
    b[0x24] = u8::from(node.last_child.is_some());
    b[entries_at..entries_at + entries.len()].copy_from_slice(&entries);
    b
}

/// Bytes disponibles para entradas en un bloque de índice.
pub fn block_capacity(block_size: usize) -> usize {
    block_size - align8(0x28 + 2 * (block_size / 512 + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(i: u32) -> Key {
        // $FILE_NAME mínimo de 0x42 + 2 bytes por carácter, con un nombre de 8 caracteres.
        let mut v = vec![0u8; 0x42 + 16];
        v[0x40] = 8;
        v[0x42..].copy_from_slice(&format!("{i:08}").encode_utf16().flat_map(|u| u.to_le_bytes()).collect::<Vec<_>>());
        Key { reference: i as u64, file_name: v }
    }

    /// Recorre el árbol en orden y devuelve las referencias.
    fn walk(t: &Tree, node: &TreeNode, out: &mut Vec<u64>, per: u64) {
        for (k, c) in &node.items {
            if let Some(c) = c {
                walk(t, &t.blocks[(*c / per) as usize], out, per);
            }
            out.push(k.reference);
        }
        if let Some(c) = node.last_child {
            walk(t, &t.blocks[(c / per) as usize], out, per);
        }
    }

    #[test]
    fn tree_keeps_order_and_fits() {
        for n in [0u32, 1, 5, 40, 41, 200, 3000] {
            let keys: Vec<Key> = (0..n).map(key).collect();
            let t = build_tree(keys, block_capacity(4096), 300, 1).unwrap();
            let mut got = Vec::new();
            walk(&t, &t.root, &mut got, 1);
            assert_eq!(got, (0..n as u64).collect::<Vec<_>>(), "n = {n}");
            for b in &t.blocks {
                let mut e = Vec::new();
                write_entries(&mut e, &b.items, b.last_child);
                assert!(e.len() <= block_capacity(4096));
            }
        }
    }
}
