//! Reconstrucción de ext2/3/4: plan de escrituras **en el sitio** que corrige lo que
//! encontró el análisis, como haría un fsck, sin escribir nada todavía.
//!
//! - Entradas que apuntan a inodos libres: se quitan. Bloques de directorio rotos: se
//!   reescriben con las entradas legibles (lo demás acaba en /lost+found).
//! - «..», «.» y tipos de archivo equivocados: se corrigen.
//! - Carpetas inalcanzables e inodos sin ninguna entrada: a /lost+found como «#inodo»
//!   (la carpeta crece si hace falta).
//! - Recuentos de enlaces, i_blocks, tamaño de carpetas y sumas de inodos.
//! - Bloques compartidos: se copian a bloques propios del segundo archivo.
//! - Índices htree que no son válidos: se rehacen con el hash de cada nombre (uno o dos
//!   niveles); si no se puede, la carpeta pasa a ser lineal (también válido en ext4).
//! - Bitmaps, contadores de grupo, sumas y superbloque; lista de huérfanos liberada.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use blocksmith_fs_core::{BlockWrite, DiffChange, DiffEntry, FsError, FsResult, RebuildPlan, TreeEntry, WritePhase};
use blocksmith_io::endian::{le_u16, le_u32};

use crate::check::{group_metadata, Bitmap, Ext4Scan};
use crate::checksum::crc32c;
use crate::dir::{
    dx_checksum, dx_count_offset, entry_len, has_tail, parse_block, parse_dx_node, write_block, write_tail, TAIL,
};
use crate::extents::{FileMap, EXTENT_MAGIC};
use crate::groups::flags as gflags;
use crate::inode::{dirent_type, flags, ino, Inode};
use crate::superblock::{ro_compat, OFFSET as SB_OFFSET, SIZE as SB_SIZE};
use crate::Ext4;

fn err(msg: impl Into<String>) -> FsError {
    FsError::Invalid(msg.into())
}

/// Bloques modificados, cada uno con la fase en la que se escribe.
struct Writer<'a, 'd> {
    fs: &'a Ext4<'d>,
    blocks: BTreeMap<u64, (WritePhase, String, Vec<u8>)>,
}

impl Writer<'_, '_> {
    fn get(&mut self, b: u64, phase: WritePhase, label: &str) -> FsResult<&mut Vec<u8>> {
        if !self.blocks.contains_key(&b) {
            let data = self.fs.block(b).map_err(err)?;
            self.blocks.insert(b, (phase, label.to_string(), data));
        }
        Ok(&mut self.blocks.get_mut(&b).expect("insertado").2)
    }
    fn put(&mut self, b: u64, phase: WritePhase, label: &str, data: Vec<u8>) {
        self.blocks.insert(b, (phase, label.to_string(), data));
    }
}

/// Asignador de bloques libres (evita los grupos sin bitmap inicializado).
struct Alloc<'a> {
    used: Bitmap,
    fs: &'a Ext4<'a>,
    allocated: Vec<u64>,
}

impl Alloc<'_> {
    fn group_of(&self, b: u64) -> usize {
        ((b - self.fs.sb.first_data_block as u64) / self.fs.sb.blocks_per_group as u64) as usize
    }
    /// `n` bloques contiguos libres, empezando a buscar cerca de `near`.
    fn run(&mut self, n: u64, near: u64) -> Option<u64> {
        let total = self.fs.sb.blocks_count;
        let first = self.fs.sb.first_data_block as u64;
        let lazy = self.fs.sb.metadata_csum() || self.fs.sb.has_ro_compat(ro_compat::GDT_CSUM);
        let ok = |s: &Self, b: u64| {
            !s.used.get(b) && !(lazy && s.fs.groups[s.group_of(b)].flags & gflags::BLOCK_UNINIT != 0)
        };
        for start in (near.max(first)..total).chain(first..near.max(first)) {
            if start + n > total {
                continue;
            }
            if (start..start + n).all(|b| ok(self, b)) {
                for b in start..start + n {
                    self.used.set(b);
                    self.allocated.push(b);
                }
                return Some(start);
            }
        }
        None
    }
}

/// Físico del bloque lógico `l` de un archivo.
fn phys(map: &FileMap, l: u64) -> Option<u64> {
    map.runs.iter().find(|r| (r.logical..r.logical + r.len as u64).contains(&l)).map(|r| r.physical + l - r.logical)
}

fn rec_len(b: &[u8], p: usize) -> usize {
    match le_u16(b, p + 4) as usize {
        0 | 65535 => 65536,
        n => n,
    }
}

/// Quita la entrada que empieza en `offset` uniéndola a la anterior.
fn remove_entry(b: &mut [u8], offset: usize) -> bool {
    let mut p = 0usize;
    let mut prev = None;
    while p < offset && p + 8 <= b.len() {
        prev = Some(p);
        let r = rec_len(b, p);
        if r < 8 {
            return false;
        }
        p += r;
    }
    if p != offset {
        return false;
    }
    match prev {
        Some(pp) => {
            let merged = (rec_len(b, pp) + rec_len(b, offset)) as u16;
            b[pp + 4..pp + 6].copy_from_slice(&merged.to_le_bytes());
        }
        None => b[offset..offset + 4].fill(0),
    }
    true
}

/// Añade una entrada aprovechando el hueco de otra; false si no cabe en el bloque.
fn insert_entry(b: &mut [u8], csum: bool, ino_n: u32, name: &[u8], ft: u8) -> bool {
    let end = if csum && has_tail(b) { b.len() - TAIL } else { b.len() };
    let need = entry_len(name.len());
    let mut p = 0usize;
    while p + 8 <= end {
        let r = rec_len(b, p);
        if r < 8 || p + r > end {
            return false;
        }
        let used_here = if le_u32(b, p) == 0 { 0 } else { entry_len(b[p + 6] as usize) };
        if r >= used_here + need {
            let at = p + used_here;
            if used_here > 0 {
                b[p + 4..p + 6].copy_from_slice(&(used_here as u16).to_le_bytes());
            }
            b[at..at + 4].copy_from_slice(&ino_n.to_le_bytes());
            b[at + 4..at + 6].copy_from_slice(&((r - used_here) as u16).to_le_bytes());
            b[at + 6] = name.len() as u8;
            b[at + 7] = ft;
            b[at + 8..at + 8 + name.len()].copy_from_slice(name);
            return true;
        }
        p += r;
    }
    false
}

/// Plan de reconstrucción. No escribe nada.
pub fn plan_rebuild(fs: &Ext4, scan: &Ext4Scan) -> FsResult<RebuildPlan> {
    if scan.journal_pending {
        return Err(FsError::Unsupported(
            "el journal tiene transacciones sin aplicar que no se pueden reproducir: monta el volumen una vez en Linux",
        ));
    }
    if !scan.unsupported.is_empty() {
        return Err(err(format!("la reconstrucción no admite estas funciones: {}", scan.unsupported.join(", "))));
    }
    let sb = &fs.sb;
    let bs = sb.block_size as u64;
    let csum = sb.metadata_csum();
    let seed = fs.csum_seed();
    let now =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as u32).unwrap_or(0);
    let mut w = Writer { fs, blocks: BTreeMap::new() };
    let mut alloc = Alloc { used: scan.used_blocks.clone(), fs, allocated: vec![] };
    let mut diff: Vec<DiffEntry> = Vec::new();
    // Inodos modificados (bytes completos) y carpetas cuya cola hay que recalcular.
    let mut inodes: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
    let mut dirty_dirs: BTreeSet<(u32, u64)> = BTreeSet::new();
    let raw_of = |inodes: &mut BTreeMap<u32, Vec<u8>>, n: u32| -> FsResult<()> {
        if let std::collections::btree_map::Entry::Vacant(v) = inodes.entry(n) {
            let st = scan.inodes.get(&n).ok_or_else(|| err(format!("inodo {n} desconocido")))?;
            v.insert(st.inode.raw.clone());
        }
        Ok(())
    };
    // Nombres y rutas según el análisis.
    let mut name_of: HashMap<u32, (u32, Vec<u8>)> = HashMap::new();
    for (d, kids) in &scan.children {
        for e in kids {
            name_of.entry(e.inode).or_insert((*d, e.name.clone()));
        }
    }
    let path_of = |n: u32| -> String {
        let mut parts = Vec::new();
        let mut cur = n;
        for _ in 0..256 {
            if cur == ino::ROOT {
                break;
            }
            match name_of.get(&cur) {
                Some((p, name)) => {
                    parts.push(String::from_utf8_lossy(name).to_string());
                    cur = *p;
                }
                None => {
                    parts.push(format!("(inodo {cur})"));
                    break;
                }
            }
        }
        parts.reverse();
        format!("/{}", parts.join("/"))
    };
    let dir_map = |d: u32| -> FsResult<&FileMap> {
        scan.inodes.get(&d).map(|s| &s.map).ok_or_else(|| err(format!("carpeta {d} desconocida")))
    };

    // ── Entradas a inodos libres ─────────────────────────────────────────────
    let mut dropped_names = 0u64;
    for (d, logical, offset) in &scan.bad_entries {
        let p = phys(dir_map(*d)?, *logical).ok_or_else(|| err("bloque de carpeta sin ubicación"))?;
        let b = w.get(p, WritePhase::Commit, "carpeta")?;
        let name = String::from_utf8_lossy(&b[offset + 8..offset + 8 + b[offset + 6] as usize]).to_string();
        if remove_entry(b, *offset) {
            dirty_dirs.insert((*d, p));
            dropped_names += 1;
            diff.push(DiffEntry {
                object_id: *d as u64,
                change: DiffChange::Dropped,
                old_path: Some(format!("{}/{name}", path_of(*d).trim_end_matches('/'))),
                new_path: None,
                is_folder: false,
                size_bytes: 0,
                note: Some("la entrada apuntaba a un inodo que no está en uso".into()),
            });
        }
    }

    // ── Tipos de archivo, «.» y «..» ─────────────────────────────────────────
    for (d, logical, offset, ft) in &scan.filetype_fix {
        let p = phys(dir_map(*d)?, *logical).ok_or_else(|| err("bloque de carpeta sin ubicación"))?;
        w.get(p, WritePhase::Commit, "carpeta")?[offset + 7] = *ft;
        dirty_dirs.insert((*d, p));
    }
    let lf = scan.lost_found;
    // lost+found indexada que recibe entradas: hay que rehacer su índice (y su mapa final).
    let mut lf_final: Option<(u32, FileMap)> = None;
    // Carpetas a mover: la cabeza de cada subárbol desconectado.
    let disconnected: BTreeSet<u32> = scan.disconnected_dirs.iter().copied().collect();
    let moved_dirs: Vec<u32> = scan
        .disconnected_dirs
        .iter()
        .copied()
        .filter(|d| !scan.parent.get(d).is_some_and(|p| disconnected.contains(p) && p != d))
        .collect();
    let mut parent_final = scan.parent.clone();
    for d in &moved_dirs {
        parent_final.insert(*d, lf.unwrap_or(ino::ROOT));
    }
    // Bloques con el «..» de las carpetas que se mueven: sin journal se escriben antes que
    // la entrada nueva en lost+found, para que un corte entre ambas deje la carpeta aún
    // desconectada (como estaba) y no colgando de un padre que no la reconoce.
    let mut early: BTreeSet<u64> = BTreeSet::new();
    for (d, (logical, offset)) in &scan.dotdot_at {
        let want = *parent_final.get(d).unwrap_or(&ino::ROOT);
        if scan.dotdot.get(d) != Some(&want) && scan.inodes.contains_key(d) {
            let p = phys(dir_map(*d)?, *logical).ok_or_else(|| err("bloque de carpeta sin ubicación"))?;
            if moved_dirs.contains(d) {
                early.insert(p);
            }
            w.get(p, WritePhase::Commit, "carpeta")?[*offset..offset + 4].copy_from_slice(&want.to_le_bytes());
            dirty_dirs.insert((*d, p));
        }
    }
    for (d, (logical, offset)) in &scan.dot_at {
        let p = phys(dir_map(*d)?, *logical).ok_or_else(|| err("bloque de carpeta sin ubicación"))?;
        if le_u32(&w.get(p, WritePhase::Commit, "carpeta")?.clone(), *offset) != *d {
            w.get(p, WritePhase::Commit, "carpeta")?[*offset..offset + 4].copy_from_slice(&d.to_le_bytes());
            dirty_dirs.insert((*d, p));
        }
    }

    // ── Bloques de directorio rotos: se reescriben con lo legible ────────────
    for (d, logical, _) in &scan.broken_blocks {
        let p = phys(dir_map(*d)?, *logical).ok_or_else(|| err("bloque de carpeta sin ubicación"))?;
        let b = w.get(p, WritePhase::Commit, "carpeta")?.clone();
        let (kept, _) = parse_block(&b, *logical, csum);
        let mut refs: Vec<(u32, &[u8], u8)> = Vec::new();
        // El primer bloque de una carpeta empieza siempre por «.» y «..».
        if *logical == 0 {
            refs.push((*d, b".".as_slice(), 2));
            refs.push((*parent_final.get(d).unwrap_or(&ino::ROOT), b"..".as_slice(), 2));
        }
        refs.extend(
            kept.iter()
                .filter(|e| *logical != 0 || (e.name != b"." && e.name != b".."))
                .map(|e| (e.inode, e.name.as_slice(), e.file_type)),
        );
        let mut nb = vec![0u8; bs as usize];
        if !write_block(&mut nb, &refs, csum) {
            return Err(err(format!("no se pudo reescribir el bloque {logical} de la carpeta {d}")));
        }
        w.put(p, WritePhase::Commit, "carpeta", nb);
        dirty_dirs.insert((*d, p));
        diff.push(DiffEntry {
            object_id: *d as u64,
            change: DiffChange::Dropped,
            old_path: Some(path_of(*d)),
            new_path: None,
            is_folder: true,
            size_bytes: 0,
            note: Some(format!(
                "bloque {logical} con entradas ilegibles: se conservan {} entradas; lo demás pasa a /lost+found",
                kept.len()
            )),
        });
    }

    // ── /lost+found ──────────────────────────────────────────────────────────
    let to_reconnect: Vec<u32> = moved_dirs.iter().chain(scan.unattached.iter()).copied().collect();
    if !to_reconnect.is_empty() {
        let lf = lf.ok_or(FsError::Unsupported("falta la carpeta /lost+found y hay elementos que reconectar"))?;
        let lf_state = &scan.inodes[&lf];
        if lf_state.inode.has_flag(flags::INLINE_DATA) {
            return Err(FsError::Unsupported("/lost+found guardada en línea (inline_data)"));
        }
        let mut lf_map = lf_state.map.clone();
        let lf_indexed = lf_state.inode.has_flag(flags::INDEX);
        raw_of(&mut inodes, lf)?;
        for n in &to_reconnect {
            let st = &scan.inodes[n];
            let name = format!("#{n}").into_bytes();
            let ft =
                if sb.has_incompat(crate::superblock::incompat::FILETYPE) { dirent_type(st.inode.mode) } else { 0 };
            let mut placed = false;
            let blocks: Vec<(u64, u64)> = lf_map
                .runs
                .iter()
                .flat_map(|r| (0..r.len as u64).map(move |k| (r.logical + k, r.physical + k)))
                .collect();
            for (l, p) in &blocks {
                // En una carpeta indexada el bloque 0 es la raíz del índice: no admite entradas.
                if lf_indexed && *l == 0 {
                    continue;
                }
                let b = w.get(*p, WritePhase::Commit, "lost+found")?;
                if insert_entry(b, csum, *n, &name, ft) {
                    dirty_dirs.insert((lf, *p));
                    placed = true;
                    break;
                }
            }
            if !placed {
                // Un bloque más para /lost+found.
                let next_logical = blocks.iter().map(|(l, _)| l + 1).max().unwrap_or(0);
                let near = blocks.last().map(|(_, p)| p + 1).unwrap_or(0);
                let nb_phys = alloc
                    .run(1, near)
                    .ok_or(FsError::Unsupported("no queda espacio libre para ampliar /lost+found"))?;
                let mut nb = vec![0u8; bs as usize];
                write_block(&mut nb, &[(*n, name.as_slice(), ft)], csum);
                w.put(nb_phys, WritePhase::Data, "lost+found (bloque nuevo)", nb);
                dirty_dirs.insert((lf, nb_phys));
                let raw = inodes.get_mut(&lf).expect("cargado");
                append_block(raw, next_logical, nb_phys, bs)?;
                lf_map.runs.push(crate::extents::Run {
                    logical: next_logical,
                    physical: nb_phys,
                    len: 1,
                    uninit: false,
                });
            }
            diff.push(DiffEntry {
                object_id: *n as u64,
                change: DiffChange::MovedToRecovered,
                old_path: None,
                new_path: Some(format!("/lost+found/#{n}")),
                is_folder: st.inode.is_dir(),
                size_bytes: if st.inode.is_dir() { 0 } else { st.inode.size },
                note: Some(if st.inode.is_dir() {
                    "carpeta que no estaba conectada al árbol del volumen".into()
                } else {
                    "archivo en uso al que no apuntaba ninguna carpeta".into()
                }),
            });
        }
        if lf_indexed && !to_reconnect.is_empty() {
            lf_final = Some((lf, lf_map));
        }
    }

    // ── Bloques compartidos: copia para el segundo propietario ───────────────
    let mut claims: HashMap<u64, u32> = HashMap::new();
    for g in 0..sb.group_count() {
        for (b, n) in group_metadata(fs, g) {
            for x in b..b + n {
                claims.insert(x, 0);
            }
        }
    }
    // Quién se queda los bloques: primero los archivos que chocan con menos otros; el
    // que choca con muchos (normalmente el dañado, con un extent que apunta donde no
    // debe) es el que copia.
    let mut claimants: HashMap<u64, Vec<u32>> = HashMap::new();
    for n in &scan.duplicates {
        let st = &scan.inodes[n];
        for r in &st.map.runs {
            for b in r.physical..r.physical + r.len as u64 {
                claimants.entry(b).or_default().push(*n);
            }
        }
    }
    let conflicts = |n: u32| -> usize {
        let st = &scan.inodes[&n];
        let others: BTreeSet<u32> = st
            .map
            .runs
            .iter()
            .flat_map(|r| r.physical..r.physical + r.len as u64)
            .flat_map(|b| claimants.get(&b).into_iter().flatten().copied())
            .filter(|o| *o != n)
            .collect();
        others.len()
            + st.map
                .runs
                .iter()
                .flat_map(|r| r.physical..r.physical + r.len as u64)
                .filter(|b| claims.get(b) == Some(&0))
                .count()
    };
    let mut order: Vec<u32> = scan.duplicates.iter().copied().collect();
    order.sort_by_key(|n| (conflicts(*n), *n));
    for n in &order {
        let st = &scan.inodes[n];
        let mut clone_runs = Vec::new();
        for r in &st.map.runs {
            let shared = (r.physical..r.physical + r.len as u64).any(|b| claims.contains_key(&b));
            if shared {
                clone_runs.push(*r);
            }
        }
        // Los bloques que este inodo no comparte quedan suyos para los siguientes.
        for r in &st.map.runs {
            for b in r.physical..r.physical + r.len as u64 {
                claims.entry(b).or_insert(*n);
            }
        }
        if clone_runs.is_empty() {
            continue;
        }
        raw_of(&mut inodes, *n)?;
        for r in clone_runs {
            let new = alloc
                .run(r.len as u64, r.physical)
                .ok_or(FsError::Unsupported("no queda espacio para copiar bloques compartidos"))?;
            for k in 0..r.len as u64 {
                let data = fs.block(r.physical + k).map_err(err)?;
                w.put(new + k, WritePhase::Data, "datos copiados", data);
            }
            let raw = inodes.get_mut(n).expect("cargado");
            remap(raw, &r, new)?;
        }
        diff.push(DiffEntry {
            object_id: *n as u64,
            change: DiffChange::DataCloned,
            old_path: Some(path_of(*n)),
            new_path: Some(path_of(*n)),
            is_folder: false,
            size_bytes: st.inode.size,
            note: Some("tenía bloques en común con otro archivo: se copian a bloques propios".into()),
        });
    }

    // ── Índices htree: se rehacen con sus hashes; si no se puede, carpeta lineal ──
    let mut to_index: BTreeMap<u32, FileMap> =
        scan.htree_bad.iter().map(|d| (*d, scan.inodes[d].map.clone())).collect();
    if let Some((d, map)) = lf_final {
        to_index.insert(d, map);
    }
    for (d, map) in &to_index {
        raw_of(&mut inodes, *d)?;
        let parent = *parent_final.get(d).unwrap_or(&ino::ROOT);
        let raw = inodes.get_mut(d).expect("cargado");
        if reindex(fs, *d, map, parent, &mut w, raw, &mut dirty_dirs)? {
            continue;
        }
        let fl = le_u32(raw, 0x20) & !flags::INDEX;
        raw[0x20..0x24].copy_from_slice(&fl.to_le_bytes());
        for r in &map.runs {
            for k in 0..r.len as u64 {
                let (l, p) = (r.logical + k, r.physical + k);
                let b = w.get(p, WritePhase::Commit, "carpeta")?.clone();
                if l == 0 {
                    let mut nb = vec![0u8; bs as usize];
                    write_block(&mut nb, &[(*d, b".".as_slice(), 2), (parent, b"..".as_slice(), 2)], csum);
                    w.put(p, WritePhase::Commit, "carpeta", nb);
                } else if parse_dx_node(&b).is_some() {
                    let mut nb = vec![0u8; bs as usize];
                    write_block(&mut nb, &[], csum);
                    w.put(p, WritePhase::Commit, "carpeta", nb);
                }
                dirty_dirs.insert((*d, p));
            }
        }
    }

    // ── Recuentos de enlaces ─────────────────────────────────────────────────
    let mut refs = scan.refs.clone();
    for n in &to_reconnect {
        *refs.entry(*n).or_default() += 1;
    }
    let mut subdirs: HashMap<u32, u32> = HashMap::new();
    for (c, p) in &parent_final {
        if c != p {
            *subdirs.entry(*p).or_default() += 1;
        }
    }
    for (n, st) in &scan.inodes {
        if *n < sb.first_ino && *n != ino::ROOT {
            continue;
        }
        let expected = if st.inode.is_dir() {
            2 + subdirs.get(n).copied().unwrap_or(0)
        } else {
            refs.get(n).copied().unwrap_or(0)
        };
        let expected =
            if st.inode.is_dir() && expected >= 65000 && sb.has_ro_compat(ro_compat::DIR_NLINK) { 1 } else { expected };
        if st.inode.links as u32 != expected && expected > 0 {
            raw_of(&mut inodes, *n)?;
            inodes.get_mut(n).expect("cargado")[0x1A..0x1C].copy_from_slice(&(expected as u16).to_le_bytes());
            diff.push(DiffEntry {
                object_id: *n as u64,
                change: DiffChange::ValenceFixed,
                old_path: Some(path_of(*n)),
                new_path: Some(path_of(*n)),
                is_folder: st.inode.is_dir(),
                size_bytes: 0,
                note: Some(format!("enlaces: {} → {expected}", st.inode.links)),
            });
        }
    }

    // ── i_blocks, tamaño de carpetas y sumas de inodos ───────────────────────
    for n in &scan.inode_fix {
        raw_of(&mut inodes, *n)?;
    }
    for (n, raw) in inodes.iter_mut() {
        let st = &scan.inodes[n];
        let i = Inode::parse(*n, raw);
        let map = if *n == lf.unwrap_or(0) {
            // /lost+found puede haber crecido.
            let mut m = st.map.clone();
            m.runs.extend(
                w.blocks
                    .iter()
                    .filter(|(_, (_, l, _))| l.starts_with("lost+found ("))
                    .map(|(b, _)| crate::extents::Run { logical: 0, physical: *b, len: 1, uninit: false }),
            );
            m
        } else {
            st.map.clone()
        };
        if !i.has_flag(flags::INLINE_DATA) && *n != ino::RESIZE && !i.is_fast_symlink() {
            let own = map.data_blocks() + map.meta.len() as u64 + (i.file_acl != 0) as u64;
            let huge = i.has_flag(flags::HUGE_FILE) && sb.has_ro_compat(ro_compat::HUGE_FILE);
            let blocks = if huge { own } else { own * (bs / 512) };
            raw[0x1C..0x20].copy_from_slice(&(blocks as u32).to_le_bytes());
            raw[0x74..0x76].copy_from_slice(&((blocks >> 32) as u16).to_le_bytes());
            if i.is_dir() {
                let size = map.data_blocks() * bs;
                raw[0x4..0x8].copy_from_slice(&(size as u32).to_le_bytes());
                raw[0x6C..0x70].copy_from_slice(&((size >> 32) as u32).to_le_bytes());
            }
        }
    }

    // ── Lista de huérfanos: se liberan ───────────────────────────────────────
    let mut cur = sb.last_orphan;
    let mut guard = 0;
    while cur != 0 && guard < 100_000 && !scan.inodes.contains_key(&cur) {
        guard += 1;
        let Ok(i) = fs.inode(cur) else { break };
        let next = i.dtime;
        let mut raw = i.raw.clone();
        raw[0x14..0x18].copy_from_slice(&now.max(1).to_le_bytes());
        inodes.insert(cur, raw);
        cur = next;
    }

    // ── Inodos y colas de carpetas a sus bloques ─────────────────────────────
    for (n, raw) in &inodes {
        let raw = if let Some(s) = seed { Inode::with_checksum(raw.clone(), *n, s) } else { raw.clone() };
        let off = fs.inode_offset(*n).ok_or_else(|| err(format!("inodo {n} fuera de rango")))?;
        let b = w.get(off / bs, WritePhase::Commit, "tabla de inodos")?;
        let o = (off % bs) as usize;
        b[o..o + raw.len()].copy_from_slice(&raw);
    }
    if let Some(s) = seed {
        for (d, p) in &dirty_dirs {
            let raw = inodes.get(d).cloned().unwrap_or_else(|| scan.inodes[d].inode.raw.clone());
            let iseed = Inode::parse(*d, &raw).csum_seed(s);
            let indexed = le_u32(&raw, 0x20) & flags::INDEX != 0;
            let b = w.get(*p, WritePhase::Commit, "carpeta")?;
            // Bloques del índice htree: suma propia (dx_tail).
            if let Some(co) = indexed.then(|| dx_count_offset(b)).flatten() {
                if let Some((at, c)) = dx_checksum(iseed, b, co) {
                    b[at..at + 4].copy_from_slice(&c.to_le_bytes());
                }
                continue;
            }
            if !has_tail(b) {
                write_tail(b);
            }
            let c = crc32c(iseed, &b[..b.len() - TAIL]);
            let l = b.len();
            b[l - 4..].copy_from_slice(&c.to_le_bytes());
        }
    }

    // ── Bitmaps, descriptores y superbloque ──────────────────────────────────
    let freed_inodes: BTreeSet<u32> = inodes.keys().copied().filter(|n| !scan.inodes.contains_key(n)).collect();
    let lazy = csum || sb.has_ro_compat(ro_compat::GDT_CSUM);
    let ipg = sb.inodes_per_group;
    let bpg = sb.blocks_per_group as u64;
    let (mut free_total, mut ifree_total) = (0u64, 0u64);
    let mut gdt_writes: BTreeMap<u64, Vec<(usize, Vec<u8>)>> = BTreeMap::new();
    for g in 0..sb.group_count() {
        let gd = &fs.groups[g as usize];
        let start = sb.first_data_block as u64 + g as u64 * bpg;
        let n = (sb.blocks_count - start).min(bpg);
        let meta: BTreeSet<u64> = group_metadata(fs, g).iter().flat_map(|(b, n)| *b..b + n).collect();
        let has_file_blocks = (start..start + n).any(|b| alloc.used.get(b) && !meta.contains(&b));
        let mut flags_v = gd.flags;
        let mut bb_csum = None;
        let mut free = 0u32;
        let block_uninit = lazy && gd.flags & gflags::BLOCK_UNINIT != 0;
        for b in start..start + n {
            if !alloc.used.get(b) {
                free += 1;
            }
        }
        if !block_uninit || has_file_blocks {
            let mut bm = if block_uninit { vec![0u8; bs as usize] } else { fs.block(gd.block_bitmap).map_err(err)? };
            for i in 0..bs * 8 {
                let set = if i < n { alloc.used.get(start + i) } else { true };
                let (byte, bit) = ((i / 8) as usize, i % 8);
                if set {
                    bm[byte] |= 1 << bit;
                } else {
                    bm[byte] &= !(1 << bit);
                }
            }
            flags_v &= !gflags::BLOCK_UNINIT;
            if let Some(s) = seed {
                bb_csum = Some(crc32c(s, &bm[..(bpg / 8) as usize]));
            }
            let old = fs.block(gd.block_bitmap).map_err(err)?;
            if old != bm || block_uninit {
                w.put(gd.block_bitmap, WritePhase::Finalize, &format!("bitmap de bloques del grupo {g}"), bm);
            }
        }
        // Inodos
        let inode_uninit = lazy && gd.flags & gflags::INODE_UNINIT != 0;
        let in_use = |num: u32| (scan.inodes.contains_key(&num) || num < sb.first_ino) && !freed_inodes.contains(&num);
        let (mut ifree, mut dirs_n) = (0u32, 0u32);
        let mut any_used = false;
        for i in 0..ipg {
            let num = g * ipg + i + 1;
            if in_use(num) {
                any_used = true;
            } else {
                ifree += 1;
            }
            if scan.inodes.get(&num).is_some_and(|s| s.inode.is_dir()) {
                dirs_n += 1;
            }
        }
        let mut ib_csum = None;
        if !inode_uninit || any_used {
            let mut ib = if inode_uninit { vec![0u8; bs as usize] } else { fs.block(gd.inode_bitmap).map_err(err)? };
            for i in 0..bs * 8 {
                let set = if i < ipg as u64 { in_use(g * ipg + i as u32 + 1) } else { true };
                let (byte, bit) = ((i / 8) as usize, i % 8);
                if set {
                    ib[byte] |= 1 << bit;
                } else {
                    ib[byte] &= !(1 << bit);
                }
            }
            flags_v &= !gflags::INODE_UNINIT;
            if let Some(s) = seed {
                ib_csum = Some(crc32c(s, &ib[..(ipg / 8) as usize]));
            }
            let old = fs.block(gd.inode_bitmap).map_err(err)?;
            if old != ib || inode_uninit {
                w.put(gd.inode_bitmap, WritePhase::Finalize, &format!("bitmap de inodos del grupo {g}"), ib);
            }
        }
        free_total += free as u64;
        ifree_total += ifree as u64;
        let new_gd = gd.updated(sb, g, free, ifree, dirs_n, flags_v, bb_csum, ib_csum);
        if new_gd != gd.raw {
            let per = (bs / sb.desc_size as u64) as usize;
            let blk = fs.gdt_blocks[g as usize / per];
            gdt_writes.entry(blk).or_default().push(((g as usize % per) * sb.desc_size as usize, new_gd));
        }
    }
    for (blk, parts) in gdt_writes {
        let b = w.get(blk, WritePhase::Finalize, "descriptores de grupo")?;
        for (off, data) in parts {
            b[off..off + data.len()].copy_from_slice(&data);
        }
    }
    let mut sbb = sb.with_counts(free_total, ifree_total as u32, true);
    sbb[0xE8..0xEC].fill(0);
    if csum {
        let c = crc32c(!0, &sbb[..0x3FC]);
        sbb[0x3FC..0x400].copy_from_slice(&c.to_le_bytes());
    }

    // ── Escrituras ───────────────────────────────────────────────────────────
    let mut writes: Vec<BlockWrite> = w
        .blocks
        .into_iter()
        .map(|(b, (phase, label, data))| BlockWrite { offset: b * bs, data, phase, label })
        .collect();
    if sbb != sb.raw {
        writes.push(BlockWrite {
            offset: SB_OFFSET,
            data: sbb,
            phase: WritePhase::Finalize,
            label: "superbloque".into(),
        });
    }
    debug_assert!(writes.iter().all(|w| w.offset != SB_OFFSET || w.data.len() == SB_SIZE));
    writes.sort_by_key(|w| (w.phase, !early.contains(&(w.offset / bs))));
    // Con journal, los metadatos van primero en una transacción del journal (un corte deja
    // la versión vieja o, al montar, la nueva); si no se puede, se escriben directamente.
    if let Ok(j) = crate::jbd2::journaled(fs, &writes) {
        writes = j;
    }

    // Árbol resultante para la vista previa.
    let dropped: BTreeSet<(u32, u32)> = scan
        .bad_entries
        .iter()
        .filter_map(|(d, l, o)| {
            scan.children.get(d)?.iter().find(|e| e.block == *l && e.offset == *o).map(|e| (*d, e.inode))
        })
        .collect();
    let mut tree_after: Vec<TreeEntry> =
        scan.entries().into_iter().filter(|e| !dropped.contains(&(e.parent as u32, e.id as u32))).collect();
    if let Some(lf) = lf {
        for n in &to_reconnect {
            let st = &scan.inodes[n];
            tree_after.push(TreeEntry {
                id: *n as u64,
                parent: lf as u64,
                name: format!("#{n}"),
                is_folder: st.inode.is_dir(),
                size_bytes: if st.inode.is_dir() { 0 } else { st.inode.size },
            });
        }
    }
    Ok(RebuildPlan {
        writes,
        diff,
        nodes_before: scan.inodes.len() as u64,
        nodes_after: scan.inodes.len() as u64,
        recovered_count: to_reconnect.len() as u64,
        lost_count: dropped_names,
        experimental: false,
        tree_after,
        root_id: ino::ROOT as u64,
    })
}

/// Rehace el índice htree de la carpeta `d` dentro de sus propios bloques: todas sus
/// entradas, ordenadas por hash y repartidas por igual entre las hojas (sin partir
/// nunca un grupo con el mismo hash), y una raíz con «.», «..» y el índice; si las hojas
/// no caben en la raíz, con un nivel de nodos intermedios (dos niveles, el máximo sin
/// largedir). Devuelve `false`, sin tocar nada, si no se puede (volumen sin dir_index,
/// carpeta cifrada o sin distinción de mayúsculas, hash no admitido, carpeta demasiado
/// grande o entradas que no caben): entonces la carpeta pasa a ser lineal.
fn reindex(
    fs: &Ext4,
    d: u32,
    map: &FileMap,
    parent: u32,
    w: &mut Writer,
    raw: &mut [u8],
    dirty: &mut BTreeSet<(u32, u64)>,
) -> FsResult<bool> {
    use crate::dir::{entry_len, parse_block};
    use crate::htree::{dir_hash, effective_version};
    let sb = &fs.sb;
    let fl = le_u32(raw, 0x20);
    if !sb.has_compat(crate::superblock::compat::DIR_INDEX) || fl & (flags::ENCRYPT | flags::CASEFOLD) != 0 {
        return Ok(false);
    }
    let stored = sb.def_hash_version;
    let version = effective_version(stored, sb);
    if dir_hash(b"", version, sb.hash_seed).is_none() {
        return Ok(false);
    }
    let bs = sb.block_size as usize;
    let csum = sb.metadata_csum();
    let mut blocks: Vec<(u64, u64)> =
        map.runs.iter().flat_map(|r| (0..r.len as u64).map(move |k| (r.logical + k, r.physical + k))).collect();
    blocks.sort_unstable();
    if blocks.first().map(|b| b.0) != Some(0) || blocks.len() < 2 {
        return Ok(false);
    }
    let limit = (bs - 0x20 - if csum { 8 } else { 0 }) / 8;
    let node_limit = (bs - 8 - if csum { 8 } else { 0 }) / 8;
    // Nodos intermedios necesarios: salen de los propios bloques de la carpeta.
    let mut nodes = 0usize;
    while blocks.len() - 1 - nodes > if nodes == 0 { limit } else { nodes * node_limit } {
        nodes += 1;
        if nodes > limit || blocks.len() < 2 + nodes {
            return Ok(false);
        }
    }
    let node_blocks = &blocks[1..1 + nodes];
    let leaves = &blocks[1 + nodes..];
    // Entradas actuales (con los cambios ya hechos por la reconstrucción).
    let mut items: Vec<(u32, u32, u32, Vec<u8>, u8)> = Vec::new();
    for (l, p) in &blocks {
        let b = match w.blocks.get(p) {
            Some((_, _, data)) => data.clone(),
            None => fs.block(*p).map_err(err)?,
        };
        for e in parse_block(&b, *l, csum).0 {
            if e.inode == 0 || e.name == b"." || e.name == b".." {
                continue;
            }
            let (h, minor) = dir_hash(&e.name, version, sb.hash_seed).expect("versión admitida");
            items.push((h, minor, e.inode, e.name, e.file_type));
        }
    }
    items.sort_by(|a, b| (a.0, a.1, &a.3).cmp(&(b.0, b.1, &b.3)));
    // Reparto: grupos con el mismo hash, hasta llenar cada hoja por igual.
    let capacity = bs - if csum { crate::dir::TAIL } else { 0 };
    let mut remaining: usize = items.iter().map(|i| entry_len(i.3.len())).sum();
    let mut assign: Vec<Vec<usize>> = vec![Vec::new(); leaves.len()];
    let (mut cur, mut fill, mut i) = (0usize, 0usize, 0usize);
    // Objetivo de cada hoja: lo que queda repartido entre las hojas que quedan.
    let mut target = remaining.div_ceil(leaves.len());
    while i < items.len() {
        let mut j = i;
        while j < items.len() && items[j].0 == items[i].0 {
            j += 1;
        }
        let size: usize = items[i..j].iter().map(|x| entry_len(x.3.len())).sum();
        if size > capacity {
            return Ok(false);
        }
        // Se pasa a la hoja siguiente si no cabe o si pasarse del objetivo aleja más que quedarse corto.
        let overshoot = (fill + size).saturating_sub(target);
        if fill > 0 && cur + 1 < leaves.len() && (fill + size > capacity || overshoot > target.saturating_sub(fill)) {
            cur += 1;
            fill = 0;
            target = remaining.div_ceil(leaves.len() - cur);
        } else if fill + size > capacity {
            return Ok(false);
        }
        assign[cur].extend(i..j);
        fill += size;
        remaining -= size;
        i = j;
    }
    // Hash mínimo de cada hoja; las vacías del final, por encima de todo lo anterior.
    let max_hash = items.last().map(|x| x.0).unwrap_or(0);
    let hashes: Vec<u32> = assign
        .iter()
        .map(|a| a.first().map(|k| items[*k].0).unwrap_or(max_hash.saturating_add(2).min(0xFFFF_FFFE)))
        .collect();
    let ft = |t: u8| if sb.has_incompat(crate::superblock::incompat::FILETYPE) { t } else { 0 };
    // Raíz: «.», «..» (hasta el final del bloque) y el índice.
    let mut root = vec![0u8; bs];
    root[0..4].copy_from_slice(&d.to_le_bytes());
    root[4..6].copy_from_slice(&12u16.to_le_bytes());
    root[6] = 1;
    root[7] = ft(2);
    root[8] = b'.';
    root[12..16].copy_from_slice(&parent.to_le_bytes());
    root[16..18].copy_from_slice(&((bs - 12) as u16).to_le_bytes());
    root[18] = 2;
    root[19] = ft(2);
    root[20..22].copy_from_slice(b"..");
    root[0x1C] = stored;
    root[0x1D] = 8;
    root[0x1E] = u8::from(nodes > 0);
    // Contador (límite, número, primer bloque) y entradas (hash, bloque) a partir de `co`.
    let put_index = |b: &mut [u8], co: usize, lim: usize, list: &[(u32, u64)]| {
        b[co..co + 2].copy_from_slice(&(lim as u16).to_le_bytes());
        b[co + 2..co + 4].copy_from_slice(&(list.len() as u16).to_le_bytes());
        b[co + 4..co + 8].copy_from_slice(&(list[0].1 as u32).to_le_bytes());
        for (k, (h, l)) in list.iter().enumerate().skip(1) {
            let o = co + 8 * k;
            b[o..o + 4].copy_from_slice(&h.to_le_bytes());
            b[o + 4..o + 8].copy_from_slice(&(*l as u32).to_le_bytes());
        }
    };
    let leaf_list: Vec<(u32, u64)> = leaves.iter().zip(&hashes).map(|((l, _), h)| (*h, *l)).collect();
    if let Some(base) = leaf_list.len().checked_div(nodes) {
        // Hojas repartidas por igual entre los nodos; cada nodo, con su hash mínimo en la raíz.
        let extra = leaf_list.len() % nodes;
        let mut top = Vec::new();
        let mut start = 0;
        for (k, (nl, np)) in node_blocks.iter().copied().enumerate() {
            let n = base + usize::from(k < extra);
            let chunk = &leaf_list[start..start + n];
            start += n;
            let mut node = vec![0u8; bs];
            // Entrada vacía que ocupa todo el bloque (así lo ven quienes leen carpetas lineales).
            node[4..6].copy_from_slice(&(bs as u16).to_le_bytes());
            put_index(&mut node, 8, node_limit, chunk);
            w.put(np, WritePhase::Commit, "carpeta (índice)", node);
            dirty.insert((d, np));
            top.push((chunk[0].0, nl));
        }
        put_index(&mut root, 0x20, limit, &top);
    } else {
        put_index(&mut root, 0x20, limit, &leaf_list);
    }
    w.put(blocks[0].1, WritePhase::Commit, "carpeta (índice)", root);
    dirty.insert((d, blocks[0].1));
    for (k, (_, p)) in leaves.iter().enumerate() {
        let refs: Vec<(u32, &[u8], u8)> =
            assign[k].iter().map(|x| (items[*x].2, items[*x].3.as_slice(), ft(items[*x].4))).collect();
        let mut nb = vec![0u8; bs];
        if !write_block(&mut nb, &refs, csum) {
            return Err(err(format!("no caben las entradas de la hoja {k} de la carpeta {d}")));
        }
        w.put(*p, WritePhase::Commit, "carpeta", nb);
        dirty.insert((d, *p));
    }
    raw[0x20..0x24].copy_from_slice(&(fl | flags::INDEX).to_le_bytes());
    Ok(true)
}

/// Añade un bloque al final de una carpeta (extents en el inodo o bloques directos).
fn append_block(raw: &mut [u8], logical: u64, physical: u64, bs: u64) -> FsResult<()> {
    let fl = le_u32(raw, 0x20);
    if fl & flags::EXTENTS != 0 {
        let ib = &mut raw[0x28..0x64];
        if le_u16(ib, 0) != EXTENT_MAGIC || le_u16(ib, 6) != 0 {
            return Err(FsError::Unsupported("/lost+found con un árbol de extents de más de un nivel"));
        }
        let (entries, max) = (le_u16(ib, 2) as usize, le_u16(ib, 4) as usize);
        // ¿Se puede alargar el último extent?
        if entries > 0 {
            let e = 12 + 12 * (entries - 1);
            let (lb, len) = (le_u32(ib, e) as u64, le_u16(ib, e + 4) as u64);
            let start = (le_u16(ib, e + 6) as u64) << 32 | le_u32(ib, e + 8) as u64;
            if len < 32768 && lb + len == logical && start + len == physical {
                ib[e + 4..e + 6].copy_from_slice(&((len + 1) as u16).to_le_bytes());
                return grow(raw, bs);
            }
        }
        if entries >= max {
            return Err(FsError::Unsupported("/lost+found no admite más extents en el inodo"));
        }
        let e = 12 + 12 * entries;
        ib[e..e + 4].copy_from_slice(&(logical as u32).to_le_bytes());
        ib[e + 4..e + 6].copy_from_slice(&1u16.to_le_bytes());
        ib[e + 6..e + 8].copy_from_slice(&((physical >> 32) as u16).to_le_bytes());
        ib[e + 8..e + 12].copy_from_slice(&(physical as u32).to_le_bytes());
        ib[2..4].copy_from_slice(&((entries + 1) as u16).to_le_bytes());
    } else {
        if logical >= 12 {
            return Err(FsError::Unsupported("/lost+found sin bloques directos libres"));
        }
        let o = 0x28 + 4 * logical as usize;
        raw[o..o + 4].copy_from_slice(&(physical as u32).to_le_bytes());
    }
    grow(raw, bs)
}

/// Aumenta en un bloque el tamaño de una carpeta (i_blocks se recalcula después).
fn grow(raw: &mut [u8], bs: u64) -> FsResult<()> {
    let size = (le_u32(raw, 0x4) as u64 | (le_u32(raw, 0x6C) as u64) << 32) + bs;
    raw[0x4..0x8].copy_from_slice(&(size as u32).to_le_bytes());
    raw[0x6C..0x70].copy_from_slice(&((size >> 32) as u32).to_le_bytes());
    Ok(())
}

/// Cambia la ubicación física de un tramo de un archivo (extent en el inodo o bloques
/// directos).
fn remap(raw: &mut [u8], run: &crate::extents::Run, new: u64) -> FsResult<()> {
    let fl = le_u32(raw, 0x20);
    let ib = &mut raw[0x28..0x64];
    if fl & flags::EXTENTS != 0 {
        if le_u16(ib, 6) != 0 {
            return Err(FsError::Unsupported(
                "copiar bloques compartidos de un archivo con un árbol de extents de varios niveles",
            ));
        }
        for i in 0..le_u16(ib, 2) as usize {
            let e = 12 + 12 * i;
            let start = (le_u16(ib, e + 6) as u64) << 32 | le_u32(ib, e + 8) as u64;
            if le_u32(ib, e) as u64 == run.logical && start == run.physical {
                ib[e + 6..e + 8].copy_from_slice(&((new >> 32) as u16).to_le_bytes());
                ib[e + 8..e + 12].copy_from_slice(&(new as u32).to_le_bytes());
                return Ok(());
            }
        }
        Err(err("no se encontró el extent a copiar"))
    } else {
        for k in 0..run.len as u64 {
            let l = run.logical + k;
            if l >= 12 {
                return Err(FsError::Unsupported("copiar bloques compartidos más allá de los bloques directos"));
            }
            let o = 4 * l as usize;
            ib[o..o + 4].copy_from_slice(&((new + k) as u32).to_le_bytes());
        }
        Ok(())
    }
}
