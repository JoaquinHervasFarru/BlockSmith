//! Verificación de ext2/3/4 en las cinco fases de un fsck clásico:
//! 1. inodos y bloques, 2. directorios, 3. conectividad, 4. recuento de enlaces,
//! 5. bitmaps y contadores. Solo lee.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use blocksmith_fs_core::{
    Finding, FsError, FsInfo, FsKind, FsResult, ObjectType, Progress, ScanResult, ScanStats, Severity, TreeEntry,
};
use serde_json::json;

use crate::checksum::crc32c;
use crate::dir::{parse_block, parse_dx_node, parse_dx_root, DirEntry};
use crate::extents::FileMap;
use crate::groups::{flags as gflags, GroupDesc};
use crate::inode::{dirent_type, flags, ino, mode, Inode};
use crate::superblock::{compat, incompat, ro_compat};
use crate::Ext4;

/// Estado de un inodo en uso tras la fase 1.
#[derive(Debug, Clone)]
pub struct InodeState {
    pub inode: Inode,
    pub map: FileMap,
}

/// Resultado del análisis, con todo lo que necesita la reconstrucción.
#[derive(Debug, Clone)]
pub struct Ext4Scan {
    pub result: ScanResult,
    pub inodes: BTreeMap<u32, InodeState>,
    /// Entradas de cada directorio (sin «.» ni «..»).
    pub children: BTreeMap<u32, Vec<DirEntry>>,
    /// Padre según la estructura (el directorio que contiene la entrada).
    pub parent: HashMap<u32, u32>,
    /// «..» de cada directorio.
    pub dotdot: HashMap<u32, u32>,
    /// Referencias a cada inodo desde entradas de directorio.
    pub refs: HashMap<u32, u32>,
    /// Bloques en uso calculados (metadatos de los grupos y de los archivos).
    pub used_blocks: Bitmap,
    /// Directorios inalcanzables desde la raíz e inodos en uso sin ninguna entrada.
    pub disconnected_dirs: Vec<u32>,
    pub unattached: Vec<u32>,
    /// Inodos con bloques reclamados por otro inodo.
    pub duplicates: BTreeSet<u32>,
    /// Entradas de directorio que hay que quitar: (directorio, bloque lógico, offset).
    pub bad_entries: Vec<(u32, u64, usize)>,
    pub lost_found: Option<u32>,
    /// Posición de «.» y «..» de cada carpeta: (bloque lógico, offset).
    pub dot_at: HashMap<u32, (u64, usize)>,
    pub dotdot_at: HashMap<u32, (u64, usize)>,
    /// Entradas con el tipo equivocado: (carpeta, bloque lógico, offset, tipo correcto).
    pub filetype_fix: Vec<(u32, u64, usize, u8)>,
    /// Bloques de directorio con entradas rotas: (carpeta, bloque lógico, offset del fallo).
    pub broken_blocks: Vec<(u32, u64, usize)>,
    /// Carpetas con un índice htree que no es válido.
    pub htree_bad: Vec<u32>,
    /// Inodos con la suma, i_blocks o el tamaño de carpeta equivocados.
    pub inode_fix: BTreeSet<u32>,
    pub journal_pending: bool,
    /// Funciones que impiden reconstruir con seguridad (bigalloc, meta_bg…).
    pub unsupported: Vec<&'static str>,
}

/// Bitmap simple de bloques.
#[derive(Debug, Clone, Default)]
pub struct Bitmap {
    words: Vec<u64>,
    len: u64,
}

impl Bitmap {
    pub fn new(len: u64) -> Self {
        Self { words: vec![0; len.div_ceil(64) as usize], len }
    }
    pub fn get(&self, i: u64) -> bool {
        i < self.len && self.words[(i / 64) as usize] >> (i % 64) & 1 == 1
    }
    /// Marca y devuelve si ya estaba marcado.
    pub fn set(&mut self, i: u64) -> bool {
        if i >= self.len {
            return false;
        }
        let w = &mut self.words[(i / 64) as usize];
        let was = *w >> (i % 64) & 1 == 1;
        *w |= 1 << (i % 64);
        was
    }
    pub fn clear(&mut self, i: u64) {
        if i < self.len {
            self.words[(i / 64) as usize] &= !(1 << (i % 64));
        }
    }
}

#[derive(Default)]
struct Findings {
    list: Vec<Finding>,
    per_code: HashMap<&'static str, usize>,
}

/// Como mucho tantos hallazgos individuales por código; el resto se resume.
const MAX_PER_CODE: usize = 200;

impl Findings {
    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        code: &'static str,
        severity: Severity,
        object_type: ObjectType,
        object_id: Option<u64>,
        path: Option<String>,
        message: String,
        details: serde_json::Value,
    ) {
        let n = self.per_code.entry(code).or_default();
        *n += 1;
        if *n <= MAX_PER_CODE {
            self.list.push(Finding {
                code: code.into(),
                severity,
                object_type,
                object_id,
                node_number: None,
                path,
                message,
                details,
            });
        }
    }
    fn simple(&mut self, code: &'static str, severity: Severity, ot: ObjectType, message: String) {
        self.push(code, severity, ot, None, None, message, json!({}));
    }
    fn finish(mut self) -> Vec<Finding> {
        for (code, n) in &self.per_code {
            if *n > MAX_PER_CODE {
                let sev = self.list.iter().find(|f| f.code == *code).map(|f| f.severity).unwrap_or(Severity::Minor);
                self.list.push(Finding {
                    code: (*code).into(),
                    severity: sev,
                    object_type: ObjectType::Header,
                    object_id: None,
                    node_number: None,
                    path: None,
                    message: format!("… y {} casos más del mismo tipo", n - MAX_PER_CODE),
                    details: json!({ "omitted": n - MAX_PER_CODE }),
                });
            }
        }
        self.list
    }
}

fn check_cancel(p: &dyn Progress) -> FsResult<()> {
    if p.is_cancelled() {
        Err(FsError::Cancelled)
    } else {
        Ok(())
    }
}

/// Bloques de metadatos de cada grupo: copia del superbloque y de los descriptores
/// (con los reservados para crecer), bitmaps y tabla de inodos.
pub fn group_metadata(fs: &Ext4, g: u32) -> Vec<(u64, u64)> {
    let sb = &fs.sb;
    let mut out = Vec::new();
    let start = sb.first_data_block as u64 + g as u64 * sb.blocks_per_group as u64;
    if !sb.has_incompat(incompat::META_BG) && sb.group_has_super(g) {
        // Superbloque y descriptores (los reservados los reclama el inodo 7).
        let mut n = 1 + fs.gdt_blocks.len() as u64;
        if !sb.has_compat(compat::RESIZE_INODE) {
            n += sb.reserved_gdt_blocks as u64;
        }
        out.push((start, n));
    } else if sb.has_incompat(incompat::META_BG) && sb.group_has_super(g) {
        out.push((start, 1));
    }
    if sb.has_incompat(incompat::META_BG) {
        let per = sb.block_size as u64 / sb.desc_size as u64;
        let meta = g as u64 / per;
        let idx = g as u64 % per;
        if meta >= sb.first_meta_bg as u64 && (idx == 0 || idx == 1 || idx == per - 1) {
            out.push((start + sb.group_has_super(g) as u64, 1));
        }
    }
    let gd = &fs.groups[g as usize];
    let itable = (sb.inodes_per_group as u64 * sb.inode_size as u64).div_ceil(sb.block_size as u64);
    out.push((gd.block_bitmap, 1));
    out.push((gd.inode_bitmap, 1));
    out.push((gd.inode_table, itable));
    out
}

fn type_name(m: u16) -> &'static str {
    match m & mode::MASK {
        mode::DIR => "carpeta",
        mode::REG => "archivo",
        mode::LNK => "enlace simbólico",
        _ => "archivo especial",
    }
}

/// Analiza el volumen sin modificar nada.
pub fn scan_volume(fs: &Ext4, progress: &mut dyn Progress) -> FsResult<Ext4Scan> {
    let sb = &fs.sb;
    let mut f = Findings::default();
    let total = sb.blocks_count;
    let bs = sb.block_size as u64;
    let seed = fs.csum_seed();
    let mut unsupported = Vec::new();
    if sb.has_ro_compat(ro_compat::BIGALLOC) {
        unsupported.push("bigalloc");
    }
    if sb.has_incompat(incompat::META_BG) {
        unsupported.push("meta_bg");
    }
    if sb.has_incompat(incompat::EA_INODE) {
        unsupported.push("ea_inode");
    }
    if sb.has_incompat(incompat::JOURNAL_DEV) {
        return Err(FsError::Unsupported("dispositivo de journal externo"));
    }

    // ── Cabecera ─────────────────────────────────────────────────────────────
    progress.phase("Superbloque y grupos");
    if sb.metadata_csum() && sb.checksum != sb.expected_checksum() {
        f.simple(
            "EXT4_SB_CHECKSUM",
            Severity::Critical,
            ObjectType::Header,
            "La suma de comprobación del superbloque no coincide".into(),
        );
    }
    if sb.state & 0x2 != 0 {
        f.simple(
            "EXT4_ERRORS_FLAG",
            Severity::Minor,
            ObjectType::Header,
            "El sistema registró errores en este volumen".into(),
        );
    }
    if sb.last_orphan != 0 {
        f.simple(
            "EXT4_ORPHAN_LIST",
            Severity::Minor,
            ObjectType::Header,
            format!("Hay inodos huérfanos pendientes de liberar (lista desde el inodo {})", sb.last_orphan),
        );
    }
    let mut journal_pending = sb.has_incompat(incompat::RECOVER);
    for (g, gd) in fs.groups.iter().enumerate() {
        if let Some(c) = GroupDesc::expected_checksum(sb, g as u32, &gd.raw) {
            if c != gd.checksum {
                f.push(
                    "EXT4_GDT_CHECKSUM",
                    Severity::Minor,
                    ObjectType::Header,
                    Some(g as u64),
                    None,
                    format!("La suma del descriptor del grupo {g} no coincide"),
                    json!({ "group": g }),
                );
            }
        }
        let itable = (sb.inodes_per_group as u64 * sb.inode_size as u64).div_ceil(bs);
        if gd.block_bitmap >= total || gd.inode_bitmap >= total || gd.inode_table + itable > total {
            f.push(
                "EXT4_GROUP_LAYOUT",
                Severity::Critical,
                ObjectType::Header,
                Some(g as u64),
                None,
                format!("El grupo {g} apunta a bitmaps o a una tabla de inodos fuera del volumen"),
                json!({ "group": g }),
            );
            return Err(FsError::Invalid(format!("descriptores de grupo dañados (grupo {g})")));
        }
    }

    // ── Fase 1: inodos y bloques ─────────────────────────────────────────────
    progress.phase("Fase 1: inodos y bloques");
    let mut used = Bitmap::new(total);
    let mut owner: HashMap<u64, u32> = HashMap::new();
    let mut dup_blocks: BTreeSet<u64> = BTreeSet::new();
    let claim =
        |used: &mut Bitmap, b: u64, n: u64, who: u32, dup: &mut BTreeSet<u64>, owner: &mut HashMap<u64, u32>| {
            for x in b..(b + n).min(total) {
                if used.set(x) {
                    dup.insert(x);
                } else if who != 0 {
                    owner.insert(x, who);
                }
            }
        };
    if sb.first_data_block > 0 {
        // Con bloques de 1 KB, el bloque 0 (arranque) queda fuera de los bitmaps.
        used.set(0);
    }
    for g in 0..sb.group_count() {
        for (b, n) in group_metadata(fs, g) {
            claim(&mut used, b, n, 0, &mut dup_blocks, &mut owner);
        }
    }
    let ipg = sb.inodes_per_group;
    let isz = sb.inode_size as usize;
    let lazy = sb.metadata_csum() || sb.has_ro_compat(ro_compat::GDT_CSUM);
    let mut inodes: BTreeMap<u32, InodeState> = BTreeMap::new();
    let mut xattr_refs: HashMap<u64, u32> = HashMap::new();
    let mut fragmented = 0u64;
    let mut inode_fix: BTreeSet<u32> = BTreeSet::new();
    for g in 0..sb.group_count() {
        check_cancel(progress)?;
        progress.advance(g as u64, sb.group_count() as u64);
        let gd = &fs.groups[g as usize];
        if lazy && gd.flags & gflags::INODE_UNINIT != 0 {
            continue;
        }
        let limit = if lazy { ipg.saturating_sub(gd.itable_unused) } else { ipg };
        if limit == 0 {
            continue;
        }
        let table = fs.dev.read_vec(gd.inode_table * bs, limit as usize * isz)?;
        for i in 0..limit {
            let number = g * ipg + i + 1;
            let raw = &table[i as usize * isz..(i as usize + 1) * isz];
            let inode = Inode::parse(number, raw);
            let reserved = number < sb.first_ino && number != ino::ROOT;
            let interesting = match number {
                ino::JOURNAL => sb.has_compat(compat::HAS_JOURNAL),
                ino::RESIZE => sb.has_compat(compat::RESIZE_INODE),
                ino::ROOT => true,
                n if n < sb.first_ino => false,
                _ => inode.in_use(),
            };
            if !interesting {
                continue;
            }
            if reserved && inode.mode == 0 && number != ino::RESIZE {
                continue;
            }
            if let Some(s) = seed {
                if !inode.checksum_ok(s) {
                    inode_fix.insert(number);
                    f.push(
                        "EXT4_INODE_CHECKSUM",
                        Severity::Minor,
                        ObjectType::File,
                        Some(number as u64),
                        None,
                        format!("La suma de comprobación del inodo {number} no coincide"),
                        json!({}),
                    );
                }
            }
            let valid_mode = matches!(
                inode.kind(),
                mode::REG | mode::DIR | mode::LNK | mode::CHR | mode::BLK | mode::FIFO | mode::SOCK
            ) || number == ino::RESIZE;
            if !valid_mode {
                f.push(
                    "EXT4_INODE_MODE",
                    Severity::Critical,
                    ObjectType::File,
                    Some(number as u64),
                    None,
                    format!("El inodo {number} tiene un tipo imposible ({:#o})", inode.mode),
                    json!({ "mode": inode.mode }),
                );
                continue;
            }
            let map = fs.file_map(&inode);
            for p in &map.problems {
                f.push(
                    "EXT4_BLOCK_MAP",
                    Severity::Critical,
                    ObjectType::Extent,
                    Some(number as u64),
                    None,
                    format!("Inodo {number}: {p}"),
                    json!({}),
                );
            }
            for r in &map.runs {
                claim(&mut used, r.physical, r.len as u64, number, &mut dup_blocks, &mut owner);
            }
            for b in &map.meta {
                claim(&mut used, *b, 1, number, &mut dup_blocks, &mut owner);
            }
            // Fragmentado: algún tramo no empieza justo donde acaba el anterior (un
            // archivo grande partido en varios extents contiguos no lo está).
            if inode.is_reg()
                && number >= sb.first_ino
                && map.runs.windows(2).any(|w| w[1].physical != w[0].physical + w[0].len as u64)
            {
                fragmented += 1;
            }
            if inode.file_acl != 0 {
                if inode.file_acl >= total {
                    f.push(
                        "EXT4_XATTR_BLOCK",
                        Severity::Critical,
                        ObjectType::File,
                        Some(number as u64),
                        None,
                        format!("Inodo {number}: el bloque de atributos extendidos está fuera del volumen"),
                        json!({}),
                    );
                } else {
                    let n = xattr_refs.entry(inode.file_acl).or_default();
                    if *n == 0 {
                        claim(&mut used, inode.file_acl, 1, 0, &mut dup_blocks, &mut owner);
                    }
                    *n += 1;
                }
            }
            // i_blocks: bloques de datos, de metadatos y de atributos, en sectores de 512 B
            // (o en bloques si el archivo es «huge»).
            if !inode.has_flag(flags::INLINE_DATA) && number != ino::RESIZE && map.problems.is_empty() {
                let own = map.data_blocks() + map.meta.len() as u64 + (inode.file_acl != 0) as u64;
                let expected = if inode.has_flag(flags::HUGE_FILE) && sb.has_ro_compat(ro_compat::HUGE_FILE) {
                    own
                } else {
                    own * (bs / 512)
                };
                if inode.blocks != expected && !inode.is_fast_symlink() {
                    inode_fix.insert(number);
                    f.push(
                        "EXT4_INODE_BLOCKS",
                        Severity::Minor,
                        ObjectType::File,
                        Some(number as u64),
                        None,
                        format!("Inodo {number}: i_blocks vale {} y debería ser {expected}", inode.blocks),
                        json!({ "found": inode.blocks, "expected": expected }),
                    );
                }
            }
            if inode.is_dir() && !inode.has_flag(flags::INLINE_DATA) && map.problems.is_empty() {
                let last = map.runs.iter().map(|r| r.logical + r.len as u64).max().unwrap_or(0);
                if inode.size < last * bs || !inode.size.is_multiple_of(bs) {
                    inode_fix.insert(number);
                    f.push(
                        "EXT4_DIR_SIZE",
                        Severity::Minor,
                        ObjectType::Folder,
                        Some(number as u64),
                        None,
                        format!("Carpeta {number}: tamaño {} y {} bloques", inode.size, last),
                        json!({ "found": inode.size, "expected": last * bs }),
                    );
                }
            }
            inodes.insert(number, InodeState { inode, map });
        }
    }
    // Bloques reclamados dos veces (por dos inodos, o por un inodo y los metadatos).
    let mut duplicates = BTreeSet::new();
    if !dup_blocks.is_empty() {
        for (ino_n, st) in &inodes {
            let hits = st
                .map
                .runs
                .iter()
                .flat_map(|r| r.physical..r.physical + r.len as u64)
                .chain(st.map.meta.iter().copied())
                .any(|b| dup_blocks.contains(&b));
            if hits {
                duplicates.insert(*ino_n);
            }
        }
        f.push(
            "EXT4_BLOCK_DUPLICATE",
            Severity::Critical,
            ObjectType::Extent,
            None,
            None,
            format!(
                "{} bloques están reclamados dos veces (inodos afectados: {})",
                dup_blocks.len(),
                duplicates.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(", ")
            ),
            json!({ "blocks": dup_blocks.len(), "inodes": duplicates }),
        );
    }
    for (b, n) in &xattr_refs {
        if let Ok(data) = fs.block(*b) {
            let stored = u32::from_le_bytes(data[4..8].try_into().expect("4 bytes"));
            if u32::from_le_bytes(data[..4].try_into().expect("4 bytes")) == 0xEA02_0000 && stored != *n {
                f.push(
                    "EXT4_XATTR_REFCOUNT",
                    Severity::Minor,
                    ObjectType::Header,
                    Some(*b),
                    None,
                    format!("El bloque de atributos {b} indica {stored} referencias y tiene {n}"),
                    json!({ "found": stored, "expected": n }),
                );
            }
        }
    }

    // ── Fase 2: directorios ──────────────────────────────────────────────────
    progress.phase("Fase 2: directorios");
    let mut children: BTreeMap<u32, Vec<DirEntry>> = BTreeMap::new();
    let mut dotdot: HashMap<u32, u32> = HashMap::new();
    let mut parent: HashMap<u32, u32> = HashMap::new();
    let mut refs: HashMap<u32, u32> = HashMap::new();
    let mut bad_entries = Vec::new();
    let mut dot_at: HashMap<u32, (u64, usize)> = HashMap::new();
    let mut dotdot_at: HashMap<u32, (u64, usize)> = HashMap::new();
    let mut filetype_fix = Vec::new();
    let mut broken_blocks = Vec::new();
    let mut htree_bad = Vec::new();
    let dirs: Vec<u32> = inodes.iter().filter(|(_, s)| s.inode.is_dir()).map(|(n, _)| *n).collect();
    let filetype = sb.has_incompat(incompat::FILETYPE);
    for (k, d) in dirs.iter().enumerate() {
        check_cancel(progress)?;
        progress.advance(k as u64, dirs.len() as u64);
        let st = &inodes[d];
        let read = fs.read_dir(&st.inode);
        for (blk, e) in &read.errors {
            broken_blocks.push((*d, *blk, e.offset));
            f.push(
                "EXT4_DIR_ENTRY",
                Severity::Critical,
                ObjectType::Folder,
                Some(*d as u64),
                None,
                format!("Carpeta {d}, bloque {blk}: {}", e.message),
                json!({ "block": blk, "offset": e.offset }),
            );
        }
        for blk in &read.bad_csum {
            f.push(
                "EXT4_DIR_CHECKSUM",
                Severity::Minor,
                ObjectType::Folder,
                Some(*d as u64),
                None,
                format!("Carpeta {d}: la suma del bloque {blk} no coincide"),
                json!({ "block": blk }),
            );
        }
        let mut seen_names: BTreeSet<Vec<u8>> = BTreeSet::new();
        let mut got_dot = false;
        let mut got_dotdot = false;
        let mut kids = Vec::new();
        for e in read.entries {
            if e.name == b"." {
                got_dot = true;
                dot_at.insert(*d, (e.block, e.offset));
                if e.inode != *d {
                    f.push(
                        "EXT4_DIR_DOT",
                        Severity::Minor,
                        ObjectType::Folder,
                        Some(*d as u64),
                        None,
                        format!("Carpeta {d}: «.» apunta al inodo {}", e.inode),
                        json!({}),
                    );
                }
                continue;
            }
            if e.name == b".." {
                got_dotdot = true;
                dotdot.insert(*d, e.inode);
                dotdot_at.insert(*d, (e.block, e.offset));
                continue;
            }
            let target = inodes.get(&e.inode);
            let valid =
                e.inode <= sb.inodes_count && target.is_some() && (e.inode >= sb.first_ino || e.inode == ino::ROOT);
            if !valid {
                f.push(
                    "EXT4_DIR_UNUSED_INODE",
                    Severity::Critical,
                    ObjectType::Folder,
                    Some(*d as u64),
                    None,
                    format!(
                        "Carpeta {d}: la entrada «{}» apunta al inodo {}, que no está en uso",
                        String::from_utf8_lossy(&e.name),
                        e.inode
                    ),
                    json!({ "inode": e.inode }),
                );
                bad_entries.push((*d, e.block, e.offset));
                continue;
            }
            let t = target.expect("comprobado");
            if filetype && e.file_type != dirent_type(t.inode.mode) {
                filetype_fix.push((*d, e.block, e.offset, dirent_type(t.inode.mode)));
                f.push(
                    "EXT4_DIR_FILETYPE",
                    Severity::Minor,
                    ObjectType::Folder,
                    Some(*d as u64),
                    None,
                    format!(
                        "Carpeta {d}: la entrada «{}» indica tipo {} y el inodo es un {}",
                        String::from_utf8_lossy(&e.name),
                        e.file_type,
                        type_name(t.inode.mode)
                    ),
                    json!({}),
                );
            }
            if !seen_names.insert(e.name.clone()) {
                f.push(
                    "EXT4_DIR_DUPLICATE",
                    Severity::Minor,
                    ObjectType::Folder,
                    Some(*d as u64),
                    None,
                    format!("Carpeta {d}: el nombre «{}» está repetido", String::from_utf8_lossy(&e.name)),
                    json!({}),
                );
            }
            if t.inode.is_dir() {
                if let Some(prev) = parent.insert(e.inode, *d) {
                    f.push(
                        "EXT4_DIR_HARDLINK",
                        Severity::Critical,
                        ObjectType::Folder,
                        Some(e.inode as u64),
                        None,
                        format!("La carpeta {} aparece en dos carpetas ({prev} y {d})", e.inode),
                        json!({}),
                    );
                }
            }
            *refs.entry(e.inode).or_default() += 1;
            kids.push(e);
        }
        if !got_dot || !got_dotdot {
            f.push(
                "EXT4_DIR_DOT",
                Severity::Minor,
                ObjectType::Folder,
                Some(*d as u64),
                None,
                format!("Carpeta {d}: falta «{}»", if got_dot { ".." } else { "." }),
                json!({}),
            );
        }
        if st.inode.has_flag(flags::INDEX) && !check_htree(fs, *d, st, &mut f) {
            htree_bad.push(*d);
        }
        children.insert(*d, kids);
    }
    parent.insert(ino::ROOT, ino::ROOT);

    // ── Fase 3: conectividad ─────────────────────────────────────────────────
    progress.phase("Fase 3: conectividad");
    let mut reached: BTreeSet<u32> = BTreeSet::new();
    let mut stack = vec![ino::ROOT];
    while let Some(d) = stack.pop() {
        if !reached.insert(d) {
            continue;
        }
        for e in children.get(&d).into_iter().flatten() {
            if inodes.get(&e.inode).is_some_and(|s| s.inode.is_dir()) && parent.get(&e.inode) == Some(&d) {
                stack.push(e.inode);
            }
        }
    }
    let mut disconnected_dirs = Vec::new();
    for d in &dirs {
        if !reached.contains(d) {
            f.push(
                "EXT4_DIR_DISCONNECTED",
                Severity::Critical,
                ObjectType::Folder,
                Some(*d as u64),
                None,
                format!("La carpeta {d} no está conectada al árbol del volumen"),
                json!({}),
            );
            disconnected_dirs.push(*d);
        } else if let (Some(dd), Some(p)) = (dotdot.get(d), parent.get(d)) {
            if dd != p {
                f.push(
                    "EXT4_DIR_PARENT",
                    Severity::Minor,
                    ObjectType::Folder,
                    Some(*d as u64),
                    None,
                    format!("Carpeta {d}: «..» apunta a {dd} y su carpeta es {p}"),
                    json!({ "found": dd, "expected": p }),
                );
            }
        }
    }
    let lost_found = children
        .get(&ino::ROOT)
        .and_then(|k| k.iter().find(|e| e.name == b"lost+found"))
        .map(|e| e.inode)
        .filter(|i| inodes.get(i).is_some_and(|s| s.inode.is_dir()));
    if lost_found.is_none() {
        f.simple(
            "EXT4_NO_LOST_FOUND",
            Severity::Cosmetic,
            ObjectType::Folder,
            "No existe la carpeta /lost+found".into(),
        );
    }

    // ── Fase 4: recuento de enlaces ──────────────────────────────────────────
    progress.phase("Fase 4: recuento de enlaces");
    let subdirs: HashMap<u32, u32> = parent.iter().filter(|(c, p)| c != p).fold(HashMap::new(), |mut m, (_, p)| {
        *m.entry(*p).or_default() += 1;
        m
    });
    let mut unattached = Vec::new();
    for (n, st) in &inodes {
        if *n < sb.first_ino && *n != ino::ROOT {
            continue;
        }
        let r = refs.get(n).copied().unwrap_or(0);
        if r == 0 && *n != ino::ROOT {
            if !st.inode.is_dir() {
                f.push(
                    "EXT4_UNATTACHED_INODE",
                    Severity::Critical,
                    ObjectType::File,
                    Some(*n as u64),
                    None,
                    format!(
                        "El inodo {n} ({}, {} bytes) está en uso pero ninguna carpeta lo contiene",
                        type_name(st.inode.mode),
                        st.inode.size
                    ),
                    json!({ "size": st.inode.size }),
                );
                unattached.push(*n);
            }
            continue;
        }
        let expected = if st.inode.is_dir() { 2 + subdirs.get(n).copied().unwrap_or(0) } else { r };
        let many =
            sb.has_ro_compat(ro_compat::DIR_NLINK) && st.inode.is_dir() && st.inode.links == 1 && expected >= 65000;
        if st.inode.links as u32 != expected && !many {
            f.push(
                "EXT4_LINK_COUNT",
                Severity::Minor,
                ObjectType::File,
                Some(*n as u64),
                None,
                format!("Inodo {n}: indica {} enlaces y tiene {expected}", st.inode.links),
                json!({ "found": st.inode.links, "expected": expected }),
            );
        }
    }

    // ── Fase 5: bitmaps y contadores ─────────────────────────────────────────
    progress.phase("Fase 5: bitmaps y contadores");
    // Metadatos de todos los grupos, con los descriptores reservados: es lo que el kernel
    // da por usado en un grupo cuyo bitmap aún no se ha inicializado (BLOCK_UNINIT).
    let mut meta = Bitmap::new(total);
    for g in 0..sb.group_count() {
        for (b, n) in group_metadata(fs, g) {
            (b..(b + n).min(total)).for_each(|x| {
                meta.set(x);
            });
        }
        if sb.group_has_super(g) && !sb.has_incompat(incompat::META_BG) {
            let start = sb.first_data_block as u64 + g as u64 * sb.blocks_per_group as u64;
            let r = start + 1 + fs.gdt_blocks.len() as u64;
            (r..(r + sb.reserved_gdt_blocks as u64).min(total)).for_each(|x| {
                meta.set(x);
            });
        }
    }
    let (mut leaked, mut unprotected) = (0u64, 0u64);
    let (mut ileak, mut iunprot) = (0u64, 0u64);
    let mut total_free = 0u64;
    let mut total_free_inodes = 0u64;
    for g in 0..sb.group_count() {
        check_cancel(progress)?;
        let gd = &fs.groups[g as usize];
        let start = sb.first_data_block as u64 + g as u64 * sb.blocks_per_group as u64;
        let n = (total - start).min(sb.blocks_per_group as u64);
        let bitmap = fs.block(gd.block_bitmap).map_err(FsError::Invalid)?;
        let block_uninit = lazy && gd.flags & gflags::BLOCK_UNINIT != 0;
        let mut free = 0u64;
        for i in 0..n {
            let on_disk = if block_uninit { None } else { Some(bitmap[(i / 8) as usize] >> (i % 8) & 1 == 1) };
            let want = used.get(start + i);
            if !want {
                free += 1;
            }
            match on_disk {
                Some(true) if !want => leaked += 1,
                Some(false) if want => unprotected += 1,
                None if want && !meta.get(start + i) => unprotected += 1,
                _ => {}
            }
        }
        total_free += free;
        if gd.free_blocks as u64 != free {
            f.push(
                "EXT4_GROUP_FREE_BLOCKS",
                Severity::Minor,
                ObjectType::Bitmap,
                Some(g as u64),
                None,
                format!("Grupo {g}: indica {} bloques libres y hay {free}", gd.free_blocks),
                json!({ "found": gd.free_blocks, "expected": free }),
            );
        }
        if let (Some(s), false) = (seed, block_uninit) {
            let len = (sb.blocks_per_group / 8) as usize;
            let c = crc32c(s, &bitmap[..len]);
            let stored = gd.block_bitmap_csum;
            let ok = if sb.desc_size >= 64 { c == stored } else { c & 0xFFFF == stored };
            if !ok {
                f.push(
                    "EXT4_BITMAP_CHECKSUM",
                    Severity::Minor,
                    ObjectType::Bitmap,
                    Some(g as u64),
                    None,
                    format!("Grupo {g}: la suma del bitmap de bloques no coincide"),
                    json!({}),
                );
            }
        }
        // Inodos
        let ibitmap = fs.block(gd.inode_bitmap).map_err(FsError::Invalid)?;
        let inode_uninit = lazy && gd.flags & gflags::INODE_UNINIT != 0;
        let (mut ifree, mut dirs_n) = (0u32, 0u32);
        for i in 0..ipg {
            let number = g * ipg + i + 1;
            let want = inodes.contains_key(&number) || number < sb.first_ino;
            if !want {
                ifree += 1;
            }
            if inodes.get(&number).is_some_and(|s| s.inode.is_dir()) {
                dirs_n += 1;
            }
            let on_disk = if inode_uninit { false } else { ibitmap[(i / 8) as usize] >> (i % 8) & 1 == 1 };
            match (on_disk, want) {
                (true, false) => ileak += 1,
                (false, true) => iunprot += 1,
                _ => {}
            }
        }
        total_free_inodes += ifree as u64;
        if gd.free_inodes != ifree || gd.used_dirs != dirs_n {
            f.push(
                "EXT4_GROUP_FREE_INODES",
                Severity::Minor,
                ObjectType::Bitmap,
                Some(g as u64),
                None,
                format!(
                    "Grupo {g}: indica {} inodos libres y {} carpetas; hay {ifree} y {dirs_n}",
                    gd.free_inodes, gd.used_dirs
                ),
                json!({}),
            );
        }
        if let (Some(s), false) = (seed, inode_uninit) {
            let c = crc32c(s, &ibitmap[..(ipg / 8) as usize]);
            let ok = if sb.desc_size >= 64 { c == gd.inode_bitmap_csum } else { c & 0xFFFF == gd.inode_bitmap_csum };
            if !ok {
                f.push(
                    "EXT4_BITMAP_CHECKSUM",
                    Severity::Minor,
                    ObjectType::Bitmap,
                    Some(g as u64),
                    None,
                    format!("Grupo {g}: la suma del bitmap de inodos no coincide"),
                    json!({}),
                );
            }
        }
    }
    if unprotected > 0 {
        f.simple(
            "EXT4_BITMAP_BLOCK_UNDERALLOC",
            Severity::Critical,
            ObjectType::Bitmap,
            format!("{unprotected} bloques en uso figuran como libres: podrían sobrescribirse"),
        );
    }
    if leaked > 0 {
        f.simple(
            "EXT4_BITMAP_BLOCK_LEAK",
            Severity::Minor,
            ObjectType::Bitmap,
            format!("{leaked} bloques marcados como usados no pertenecen a nada"),
        );
    }
    if iunprot > 0 {
        f.simple(
            "EXT4_BITMAP_INODE_UNDERALLOC",
            Severity::Critical,
            ObjectType::Bitmap,
            format!("{iunprot} inodos en uso figuran como libres"),
        );
    }
    if ileak > 0 {
        f.simple(
            "EXT4_BITMAP_INODE_LEAK",
            Severity::Minor,
            ObjectType::Bitmap,
            format!("{ileak} inodos marcados como usados no están en uso"),
        );
    }
    if sb.free_blocks != total_free || sb.free_inodes as u64 != total_free_inodes {
        f.simple(
            "EXT4_FREE_COUNT",
            Severity::Minor,
            ObjectType::Header,
            format!(
                "El superbloque indica {} bloques y {} inodos libres; hay {total_free} y {total_free_inodes}",
                sb.free_blocks, sb.free_inodes
            ),
        );
    }

    // Journal
    if sb.has_compat(compat::HAS_JOURNAL) {
        if let Some(j) = inodes.get(&ino::JOURNAL) {
            if let Some(first) = j.map.runs.first() {
                if let Some(js) = fs.block(first.physical).ok().and_then(|b| crate::jbd2::parse(&b)) {
                    journal_pending |= js.start != 0;
                } else {
                    f.simple(
                        "EXT4_JOURNAL_SUPERBLOCK",
                        Severity::Critical,
                        ObjectType::Header,
                        "El superbloque del journal no es válido".into(),
                    );
                }
            }
        }
    }
    if journal_pending {
        f.simple(
            "EXT4_JOURNAL_PENDING",
            Severity::Minor,
            ObjectType::Header,
            "El journal tiene transacciones sin aplicar: el volumen no se desmontó limpiamente".into(),
        );
    }
    if !unsupported.is_empty() {
        f.simple(
            "EXT4_FEATURE_LIMITED",
            Severity::Cosmetic,
            ObjectType::Header,
            format!("Funciones que limitan la reconstrucción: {}", unsupported.join(", ")),
        );
    }

    let files = inodes.iter().filter(|(n, s)| **n >= sb.first_ino && !s.inode.is_dir()).count() as u64;
    let folders = dirs.len() as u64;
    let result = ScanResult {
        info: FsInfo {
            kind: FsKind::Ext4,
            name: Some(sb.volume_name.clone()).filter(|n| !n.is_empty()),
            block_size: sb.block_size,
            total_blocks: total,
            free_blocks: sb.free_blocks,
            journaled: sb.has_compat(compat::HAS_JOURNAL),
            case_sensitive: !sb.has_incompat(incompat::CASEFOLD),
        },
        stats: ScanStats {
            nodes_total: inodes.len() as u64,
            nodes_damaged: duplicates.len() as u64,
            files,
            folders,
            fragmentation_pct: if files > 0 { 100.0 * fragmented as f32 / files as f32 } else { 0.0 },
        },
        findings: f.finish(),
    };
    Ok(Ext4Scan {
        result,
        inodes,
        children,
        parent,
        dotdot,
        refs,
        used_blocks: used,
        disconnected_dirs,
        unattached,
        duplicates,
        bad_entries,
        lost_found,
        dot_at,
        dotdot_at,
        filetype_fix,
        broken_blocks,
        htree_bad,
        inode_fix,
        journal_pending,
        unsupported,
    })
}

/// Comprueba la estructura del índice htree (sin recalcular los hashes).
/// Devuelve false si no es válido.
fn check_htree(fs: &Ext4, d: u32, st: &InodeState, f: &mut Findings) -> bool {
    let problem = |f: &mut Findings, msg: String| {
        f.push(
            "EXT4_HTREE",
            Severity::Minor,
            ObjectType::Folder,
            Some(d as u64),
            None,
            format!("Carpeta {d}: {msg}"),
            json!({}),
        );
        false
    };
    if !fs.sb.has_compat(compat::DIR_INDEX) {
        return problem(f, "tiene índice htree, pero el volumen no admite índices".into());
    }
    let blocks: u64 = st.map.runs.iter().map(|r| r.logical + r.len as u64).max().unwrap_or(0);
    let phys = |l: u64| {
        st.map
            .runs
            .iter()
            .find(|r| (r.logical..r.logical + r.len as u64).contains(&l))
            .map(|r| r.physical + l - r.logical)
    };
    let seed = fs.csum_seed().map(|s| st.inode.csum_seed(s));
    // Suma de un bloque del índice (metadata_csum).
    let dx_ok = |b: &[u8]| {
        let Some(s) = seed else { return true };
        let Some(co) = crate::dir::dx_count_offset(b) else { return false };
        crate::dir::dx_checksum(s, b, co)
            .is_some_and(|(at, c)| u32::from_le_bytes(b[at..at + 4].try_into().expect("4")) == c)
    };
    let Some(root_block) = phys(0).and_then(|p| fs.block(p).ok()) else {
        return problem(f, "no se puede leer la raíz del índice htree".into());
    };
    let Some(root) = parse_dx_root(&root_block) else {
        return problem(f, "la raíz del índice htree no es válida".into());
    };
    if !dx_ok(&root_block) {
        return problem(f, "la suma de la raíz del índice htree no coincide".into());
    }
    // Capacidad esperada de cada bloque del índice: lo que cabe tras el contador (y la
    // cola dx_tail de 8 bytes con metadata_csum).
    let bs = fs.sb.block_size as usize;
    let tail = if seed.is_some() { 8 } else { 0 };
    let limit_of = |count_offset: usize| ((bs - count_offset - tail) / 8) as u16;
    let root_co = 0x18 + root_block[0x18 + 5] as usize;
    if root.limit != limit_of(root_co) {
        return problem(
            f,
            format!("la raíz del índice indica capacidad {} y debería ser {}", root.limit, limit_of(root_co)),
        );
    }
    let max_levels = if fs.sb.has_incompat(incompat::LARGEDIR) { 2 } else { 1 };
    if root.indirect_levels > max_levels || !matches!(root.hash_version, 0..=5) {
        return problem(f, format!("índice htree con {} niveles y hash {}", root.indirect_levels, root.hash_version));
    }
    let mut frontier = root.entries.clone();
    for _ in 0..root.indirect_levels {
        let mut next = Vec::new();
        for (parent_hash, blk) in &frontier {
            let block = phys(*blk as u64).and_then(|p| fs.block(p).ok());
            match block.as_deref().and_then(parse_dx_node) {
                Some(_) if block.as_deref().is_some_and(|b| u16::from_le_bytes([b[8], b[9]]) != limit_of(8)) => {
                    return problem(f, format!("el nodo del índice en el bloque {blk} tiene una capacidad imposible"))
                }
                // La primera entrada de un nodo no guarda hash (ahí va el contador): hereda
                // el de la entrada del nivel superior que apunta al nodo.
                Some(mut e) if dx_ok(block.as_deref().expect("leído")) => {
                    if let Some(first) = e.first_mut() {
                        first.0 = *parent_hash;
                    }
                    next.extend(e)
                }
                Some(_) => return problem(f, format!("la suma del nodo del índice en el bloque {blk} no coincide")),
                None => return problem(f, format!("el nodo del índice en el bloque {blk} no es válido")),
            }
        }
        frontier = next;
    }
    let mut last = 0u32;
    for (i, (hash, blk)) in frontier.iter().enumerate() {
        if *blk as u64 >= blocks || *blk == 0 {
            return problem(f, format!("el índice apunta al bloque {blk}, fuera de la carpeta"));
        }
        if i > 0 && *hash < last {
            return problem(f, "las entradas del índice no están ordenadas por hash".into());
        }
        last = *hash;
    }
    // Cada entrada debe estar en la hoja que le toca por su hash: entre el mínimo de la
    // hoja y el de la siguiente (incluido, como admite e2fsck). Las carpetas cifradas o
    // sin distinción de mayúsculas usan otro hash y no se comprueban aquí.
    let version = crate::htree::effective_version(root.hash_version, &fs.sb);
    let hashed = !st.inode.has_flag(flags::ENCRYPT) && !st.inode.has_flag(flags::CASEFOLD);
    if hashed && crate::htree::dir_hash(b"", version, fs.sb.hash_seed).is_some() {
        let csum_tail = seed.is_some();
        for (i, (hash, blk)) in frontier.iter().enumerate() {
            let min = if i == 0 { 0 } else { hash & !1 };
            let max = frontier.get(i + 1).map(|(h, _)| h & !1).unwrap_or(u32::MAX);
            let Some(b) = phys(*blk as u64).and_then(|p| fs.block(p).ok()) else { continue };
            for e in parse_block(&b, *blk as u64, csum_tail).0.iter().filter(|e| e.inode != 0) {
                let (h, _) = crate::htree::dir_hash(&e.name, version, fs.sb.hash_seed).expect("versión admitida");
                if h < min || h > max {
                    return problem(
                        f,
                        format!(
                            "«{}» está en la hoja del bloque {blk} y su hash ({h:#010x}) no corresponde a esa hoja",
                            String::from_utf8_lossy(&e.name)
                        ),
                    );
                }
            }
        }
    }
    true
}

impl Ext4Scan {
    /// Árbol de directorio para las vistas: id = número de inodo, padre = carpeta que
    /// lo contiene. Un archivo con varios enlaces duros aparece en cada carpeta.
    pub fn entries(&self) -> Vec<TreeEntry> {
        let mut out = vec![TreeEntry {
            id: ino::ROOT as u64,
            parent: 1,
            name: self.result.info.name.clone().unwrap_or_else(|| "/".into()),
            is_folder: true,
            size_bytes: 0,
        }];
        for (d, kids) in &self.children {
            for e in kids {
                if let Some(st) = self.inodes.get(&e.inode) {
                    out.push(TreeEntry {
                        id: e.inode as u64,
                        parent: *d as u64,
                        name: String::from_utf8_lossy(&e.name).to_string(),
                        is_folder: st.inode.is_dir(),
                        size_bytes: if st.inode.is_dir() { 0 } else { st.inode.size },
                    });
                }
            }
        }
        out
    }
}
