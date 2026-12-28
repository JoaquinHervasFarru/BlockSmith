//! Verificación de un volumen NTFS, por etapas como un chkdsk:
//!
//! 0. Cabeceras: sector de arranque y su copia, $MFTMirr, volumen sucio y $LogFile.
//! 1. Registros: firma y fixups, atributos, tramos fuera del volumen, clústeres
//!    compartidos, tamaños, $FILE_NAME y bandera de carpeta.
//! 2. Índices $I30: estructura, orden de los nombres y entradas que apuntan a registros
//!    borrados, reutilizados o que no tienen ese nombre.
//! 3. Conectividad: cada nombre debe estar en el índice de su carpeta; padres válidos y
//!    número de enlaces.
//! 4. Mapas de bits: $Bitmap (clústeres) y el de la MFT (registros).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use blocksmith_fs_core::{
    Finding, FsError, FsInfo, FsKind, FsResult, ObjectType, Progress, ScanResult, ScanStats, Severity, TreeEntry,
};
use blocksmith_io::endian::le_u16;
use serde_json::json;

use crate::attributes::{kind, namespace, Body, FileName};
use crate::mft::{reference, sys, RecordError};
use crate::volume::{DirEntry, File, Ntfs};

/// Mapa de bits en memoria.
#[derive(Debug, Clone, Default)]
pub struct Bitmap {
    words: Vec<u64>,
    len: u64,
}

impl Bitmap {
    pub fn new(len: u64) -> Self {
        Self { words: vec![0; len.div_ceil(64) as usize], len }
    }
    pub fn from_bytes(b: &[u8], len: u64) -> Self {
        let mut m = Self::new(len);
        for i in 0..len.min(b.len() as u64 * 8) {
            if b[(i / 8) as usize] & (1 << (i % 8)) != 0 {
                m.set(i);
            }
        }
        m
    }
    pub fn get(&self, i: u64) -> bool {
        i < self.len && self.words[(i / 64) as usize] & (1 << (i % 64)) != 0
    }
    pub fn set(&mut self, i: u64) {
        if i < self.len {
            self.words[(i / 64) as usize] |= 1 << (i % 64);
        }
    }
    pub fn clear(&mut self, i: u64) {
        if i < self.len {
            self.words[(i / 64) as usize] &= !(1 << (i % 64));
        }
    }
    pub fn len(&self) -> u64 {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn count(&self) -> u64 {
        self.words.iter().map(|w| w.count_ones() as u64).sum()
    }
    /// Bytes en el formato de NTFS (bit 0 del byte 0 = primer elemento).
    pub fn to_bytes(&self, size: usize) -> Vec<u8> {
        let mut out = vec![0u8; size];
        for i in 0..self.len.min(size as u64 * 8) {
            if self.get(i) {
                out[(i / 8) as usize] |= 1 << (i % 8);
            }
        }
        out
    }
}

struct Findings(Vec<Finding>);

impl Findings {
    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        code: &str,
        severity: Severity,
        object_type: ObjectType,
        object_id: Option<u64>,
        path: Option<String>,
        message: String,
        details: serde_json::Value,
    ) {
        self.0.push(Finding {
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
    fn header(&mut self, code: &str, severity: Severity, message: String) {
        self.push(code, severity, ObjectType::Header, None, None, message, json!({}));
    }
}

/// Lo que se sabe de cada archivo tras el análisis.
#[derive(Debug, Clone)]
pub struct FileInfo {
    pub number: u64,
    pub sequence: u16,
    pub is_dir: bool,
    pub links: u16,
    /// Nombres (sin los DOS), cada uno con su carpeta padre.
    pub names: Vec<FileName>,
    /// Atributos $FILE_NAME de cualquier espacio de nombres: lo que cuenta Windows como
    /// enlaces (un nombre largo y su nombre corto DOS en atributos separados son dos).
    pub name_attrs: u16,
    pub size: u64,
}

/// Resultado del análisis, con lo que necesita la reparación.
#[derive(Debug, Clone)]
pub struct NtfsScan {
    pub result: ScanResult,
    pub files: BTreeMap<u64, FileInfo>,
    /// Entradas de cada carpeta (sin nombres DOS).
    pub children: BTreeMap<u64, Vec<DirEntry>>,
    /// Carpetas con el índice dañado o desordenado (se reconstruye).
    pub bad_indexes: BTreeSet<u64>,
    /// Entradas de índice que apuntan a registros que no corresponden: (carpeta, referencia).
    pub stale_entries: Vec<(u64, u64)>,
    /// Nombres que no están en el índice de su carpeta: (archivo, nombre).
    pub missing_entries: Vec<(u64, FileName)>,
    /// Archivos cuyo padre no es válido (se llevan a una carpeta de recuperados).
    pub orphans: BTreeSet<u64>,
    /// Registros en uso dañados (ilegibles).
    pub damaged_records: BTreeSet<u64>,
    /// Clústeres en uso según los atributos y registros en uso.
    pub used_clusters: Bitmap,
    pub used_records: Bitmap,
    pub link_fixes: BTreeMap<u64, u16>,
    /// $LogFile sin indicar un cierre limpio (la reparación lo reinicia).
    pub logfile_active: bool,
    pub volume_dirty: bool,
}

/// Estado del $LogFile según la más reciente de sus dos páginas de reinicio.
#[derive(Debug, Clone)]
pub struct LogState {
    pub clean: bool,
    pub details: serde_json::Value,
}

/// ¿Está el $LogFile limpio? `None` si no se reconoce su formato. Hay dos copias de la
/// página de reinicio (al principio y tras una página del sistema); manda la que tenga el
/// LSN más alto. Está sucio si tiene clientes abiertos y no indica que el volumen se
/// cerró limpiamente.
pub fn logfile_state(fs: &Ntfs) -> Option<LogState> {
    let f = fs.file(sys::LOGFILE).ok()?;
    let data = fs.read_data(&f, "").ok()?;
    if data.len() < 4096 {
        return None;
    }
    // ntfs-3g y chkdsk lo dejan relleno de 0xFF al vaciarlo.
    if data[..4096].iter().all(|b| *b == 0xFF) {
        return Some(LogState { clean: true, details: json!({ "empty": true }) });
    }
    let page = |at: usize| -> Option<(u64, u16, u16, u16, usize)> {
        let h = data.get(at..at + 0x20)?;
        if &h[..4] != b"RSTR" && &h[..4] != b"CHKD" {
            return None;
        }
        let size = blocksmith_io::endian::le_u32(h, 0x10) as usize;
        if !(512..=65536).contains(&size) || !size.is_power_of_two() || at + size > data.len() {
            return None;
        }
        let mut p = data[at..at + size].to_vec();
        crate::mft::apply_fixups(&mut p).ok()?;
        let ra = le_u16(&p, 0x18) as usize;
        if ra + 0x10 > p.len() {
            return None;
        }
        Some((
            blocksmith_io::endian::le_u64(&p, ra),
            le_u16(&p, ra + 0x0C),
            le_u16(&p, ra + 0x0E),
            le_u16(&p, 0x1C),
            size,
        ))
    };
    let first = page(0);
    let second = first.map(|x| x.4).or(Some(4096)).and_then(page);
    let best = match (first, second) {
        (Some(a), Some(b)) => Some(if b.0 > a.0 { b } else { a }),
        (a, b) => a.or(b),
    }?;
    let (lsn, in_use, flags, major, _) = best;
    Some(LogState {
        clean: in_use == 0xFFFF || flags & 0x0002 != 0,
        details: json!({ "lsn": lsn, "client_in_use": in_use, "flags": flags, "major": major,
            "pages": [first.map(|x| (x.0, x.1, x.2)), second.map(|x| (x.0, x.1, x.2))] }),
    })
}

/// ¿Está el $LogFile limpio? `None` si no se reconoce su formato.
pub fn logfile_clean(fs: &Ntfs) -> Option<bool> {
    logfile_state(fs).map(|s| s.clean)
}

pub fn scan_volume(fs: &Ntfs, progress: &mut dyn Progress) -> FsResult<NtfsScan> {
    let mut f = Findings(Vec::new());
    let cs = fs.cluster_size();
    let total = fs.boot.total_clusters();
    let records = fs.record_count();

    // ── Etapa 0: cabeceras ──────────────────────────────────────────────────
    progress.phase("Sector de arranque y $MFTMirr");
    let backup_at = fs.boot.backup_offset();
    if backup_at + 512 <= fs.dev.len() {
        let backup = fs.dev.read_vec(backup_at, 512)?;
        if backup != fs.boot.raw {
            f.header(
                "NTFS_BOOT_BACKUP",
                Severity::Minor,
                "La copia del sector de arranque (al final del volumen) no coincide con el original".into(),
            );
        }
    } else {
        f.header("NTFS_BOOT_BACKUP", Severity::Minor, "Falta la copia del sector de arranque".into());
    }
    if let Ok(mirror) = fs.file(sys::MFTMIRR).and_then(|m| fs.read_data(&m, "")) {
        let n = (mirror.len() as u64 / fs.record_size()).min(records);
        for r in 0..n {
            let rs = fs.record_size() as usize;
            let copy = &mirror[r as usize * rs..(r as usize + 1) * rs];
            if fs.raw_record(r).ok().as_deref() != Some(copy) {
                f.push(
                    "NTFS_MFTMIRR",
                    Severity::Minor,
                    ObjectType::Header,
                    Some(r),
                    None,
                    format!("$MFTMirr no coincide con el registro {r} de la MFT"),
                    json!({ "record": r }),
                );
            }
        }
    } else {
        f.header("NTFS_MFTMIRR", Severity::Critical, "$MFTMirr no se puede leer".into());
    }
    let volume_dirty = fs.volume_flags & 0x0001 != 0;
    if volume_dirty {
        f.header(
            "NTFS_VOLUME_DIRTY",
            Severity::Minor,
            "El volumen está marcado como sucio: no se desmontó limpiamente o Windows pidió revisarlo".into(),
        );
    }
    let logfile = logfile_state(fs);
    let logfile_active = logfile.as_ref().is_some_and(|l| !l.clean);
    // Windows 8 y posteriores (formato 2.0) dejan el registro así también tras un
    // desmontaje limpio: no basta para saber si hay operaciones pendientes. Se avisa y la
    // reparación lo reinicia (como chkdsk y ntfs-3g), para que Windows no reaplique nada
    // viejo encima de lo reparado.
    match logfile {
        Some(l) if l.clean => {}
        Some(l) => f.push(
            "NTFS_LOGFILE_ACTIVE",
            Severity::Cosmetic,
            ObjectType::Header,
            None,
            None,
            "$LogFile no indica un cierre limpio (habitual en Windows 8 y posteriores); si se repara, se reinicia"
                .into(),
            l.details,
        ),
        None => f.header("NTFS_LOGFILE", Severity::Minor, "$LogFile no tiene un formato reconocible".into()),
    }

    // ── Etapa 1: registros ──────────────────────────────────────────────────
    progress.phase("Registros de la MFT");
    let mft_bitmap = fs
        .file(sys::MFT)
        .ok()
        .and_then(|m| m.attrs(kind::BITMAP, "").first().and_then(|a| fs.attr_value(a).ok()))
        .map(|b| Bitmap::from_bytes(&b, records))
        .ok_or_else(|| FsError::Invalid("el mapa de bits de la MFT no se puede leer".into()))?;
    let mut used_records = Bitmap::new(records);
    let mut used_clusters = Bitmap::new(total);
    let mut dup_clusters: BTreeSet<u64> = BTreeSet::new();
    let mut files: BTreeMap<u64, FileInfo> = BTreeMap::new();
    let mut loaded: BTreeMap<u64, File> = BTreeMap::new();
    let mut damaged_records = BTreeSet::new();
    let mut extension_of: BTreeMap<u64, u64> = BTreeMap::new();
    let mut fragmented = 0u64;
    for n in 0..records {
        if n % 4096 == 0 {
            progress.advance(n, records);
            if progress.is_cancelled() {
                return Err(FsError::Cancelled);
            }
        }
        let marked = mft_bitmap.get(n);
        // Más allá de lo inicializado de la MFT, los registros están reservados aunque el
        // mapa de bits los marque: no se leen ni cuentan como dañados.
        if (n + 1) * fs.record_size() > fs.mft_initialized {
            if marked {
                used_records.set(n);
            }
            continue;
        }
        let rec = match fs.record(n) {
            Ok(r) => r,
            Err(RecordError::NoSignature) if !marked => continue,
            // Registro aún sin preparar (todo ceros) pero reservado en el mapa de bits.
            Err(RecordError::NoSignature) if fs.raw_record(n).is_ok_and(|b| b.iter().all(|x| *x == 0)) => {
                used_records.set(n);
                continue;
            }
            Err(e) => {
                if marked {
                    damaged_records.insert(n);
                    used_records.set(n);
                    f.push(
                        "NTFS_RECORD_DAMAGED",
                        Severity::Critical,
                        ObjectType::Node,
                        Some(n),
                        None,
                        format!("Registro {n} de la MFT ilegible: {}", describe(&e)),
                        json!({ "record": n }),
                    );
                }
                continue;
            }
        };
        // Registros reservados 12–15: sin uso, pero marcados en el mapa de bits.
        if (12..sys::FIRST_USER).contains(&n) {
            used_records.set(n);
            continue;
        }
        if !rec.in_use() {
            continue;
        }
        used_records.set(n);
        if rec.base != 0 {
            extension_of.insert(n, reference(rec.base).0);
            continue;
        }
        let file = fs.file_from(rec);
        for p in &file.problems {
            f.push(
                "NTFS_ATTRIBUTE",
                Severity::Critical,
                ObjectType::File,
                Some(n),
                None,
                format!("Registro {n}: {p}"),
                json!({}),
            );
        }
        // Clústeres de todos los atributos no residentes.
        let mut runs_total = 0usize;
        for (_, a) in &file.attributes {
            let Body::NonResident { runs, allocated, size, initialized, compression_unit, .. } = &a.body else {
                continue;
            };
            runs_total += runs.iter().filter(|r| r.lcn.is_some()).count();
            for r in runs {
                let Some(l) = r.lcn else { continue };
                if l + r.len > total {
                    f.push(
                        "NTFS_RUN_OUT_OF_RANGE",
                        Severity::Critical,
                        ObjectType::Extent,
                        Some(n),
                        None,
                        format!("Registro {n}: un tramo del atributo {:#x} sale del volumen", a.kind),
                        json!({ "lcn": l, "len": r.len }),
                    );
                    continue;
                }
                for c in l..l + r.len {
                    if used_clusters.get(c) {
                        dup_clusters.insert(c);
                    }
                    used_clusters.set(c);
                }
            }
            if let Body::NonResident { start_vcn: 0, .. } = a.body {
                let mapped: u64 = crate::volume::runs_of(&file.attrs(a.kind, &a.name).into_iter().collect::<Vec<_>>())
                    .iter()
                    .map(|r| r.len)
                    .sum();
                let bad_sizes = initialized > size || size > allocated;
                let bad_alloc = *compression_unit == 0 && mapped * cs != *allocated;
                if bad_sizes || bad_alloc {
                    f.push(
                        "NTFS_ATTR_SIZE",
                        Severity::Minor,
                        ObjectType::File,
                        Some(n),
                        None,
                        format!(
                            "Registro {n}: tamaños incoherentes en el atributo {:#x} (datos {size}, iniciados {initialized}, asignados {allocated}, tramos {})",
                            a.kind,
                            mapped * cs
                        ),
                        json!({}),
                    );
                }
            }
        }
        if runs_total > 1 && !file.attrs(kind::DATA, "").is_empty() {
            fragmented += 1;
        }
        let names: Vec<FileName> = file.file_names().into_iter().filter(|x| x.namespace != namespace::DOS).collect();
        let is_dir = file.record.is_dir();
        let has_index = !file.attrs(kind::INDEX_ROOT, "$I30").is_empty();
        if is_dir != has_index && n != sys::EXTEND && n >= sys::FIRST_USER {
            f.push(
                "NTFS_DIR_FLAG",
                Severity::Minor,
                ObjectType::Folder,
                Some(n),
                None,
                format!(
                    "Registro {n}: {}",
                    if is_dir {
                        "marcado como carpeta pero sin índice"
                    } else {
                        "tiene índice pero no está marcado como carpeta"
                    }
                ),
                json!({}),
            );
        }
        if names.is_empty() && n >= sys::FIRST_USER {
            f.push(
                "NTFS_FILE_NAME_MISSING",
                Severity::Critical,
                ObjectType::File,
                Some(n),
                None,
                format!("Registro {n} en uso sin ningún $FILE_NAME"),
                json!({}),
            );
        }
        let size = file.attrs(kind::DATA, "").iter().find_map(|a| match a.body {
            Body::NonResident { start_vcn: 0, size, .. } => Some(size),
            Body::Resident { ref value } => Some(value.len() as u64),
            _ => None,
        });
        files.insert(
            n,
            FileInfo {
                number: n,
                sequence: file.record.sequence,
                is_dir: is_dir && has_index,
                links: file.record.links,
                name_attrs: file.file_names().len() as u16,
                names,
                size: size.unwrap_or(0),
            },
        );
        loaded.insert(n, file);
    }
    // Clústeres compartidos: quién los usa.
    if !dup_clusters.is_empty() {
        let mut owners: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
        for (n, file) in &loaded {
            for (_, a) in &file.attributes {
                if let Body::NonResident { runs, .. } = &a.body {
                    for r in runs {
                        if let Some(l) = r.lcn {
                            for c in dup_clusters.range(l..l + r.len) {
                                owners.entry(*c).or_default().insert(*n);
                            }
                        }
                    }
                }
            }
        }
        let mut groups: BTreeMap<Vec<u64>, u64> = BTreeMap::new();
        for o in owners.values() {
            *groups.entry(o.iter().copied().collect()).or_default() += 1;
        }
        for (who, count) in groups {
            f.push(
                "NTFS_CLUSTER_DUPLICATE",
                Severity::Critical,
                ObjectType::Extent,
                who.first().copied(),
                None,
                format!("{count} clústeres los usan a la vez los registros {who:?}"),
                json!({ "records": who, "clusters": count }),
            );
        }
    }
    // Registros de extensión que ningún archivo reclama.
    let claimed: HashSet<u64> = loaded.values().flat_map(|x| x.extensions.iter().copied()).collect();
    for (ext, base) in &extension_of {
        if !claimed.contains(ext) {
            f.push(
                "NTFS_EXTENSION_ORPHAN",
                Severity::Minor,
                ObjectType::Node,
                Some(*ext),
                None,
                format!("El registro de extensión {ext} dice ser del registro {base}, que no lo usa"),
                json!({ "base": base }),
            );
        }
    }

    // ── Etapa 2: índices ────────────────────────────────────────────────────
    progress.phase("Índices de carpeta");
    let mut children: BTreeMap<u64, Vec<DirEntry>> = BTreeMap::new();
    let mut bad_indexes = BTreeSet::new();
    let mut stale_entries = Vec::new();
    let mut indexed: HashSet<(u64, u64, Vec<u16>)> = HashSet::new();
    let mut refs: HashMap<u64, u16> = HashMap::new();
    for (d, file) in &loaded {
        if !files[d].is_dir {
            continue;
        }
        let listing = fs.read_dir(file);
        for p in &listing.problems {
            bad_indexes.insert(*d);
            f.push(
                "NTFS_INDEX",
                Severity::Critical,
                ObjectType::Folder,
                Some(*d),
                None,
                format!("Carpeta {d}: {p}"),
                json!({}),
            );
        }
        for w in listing.entries.windows(2) {
            if fs.collate(&w[0].name.units, &w[1].name.units) != std::cmp::Ordering::Less {
                bad_indexes.insert(*d);
                f.push(
                    "NTFS_INDEX_ORDER",
                    Severity::Critical,
                    ObjectType::Folder,
                    Some(*d),
                    None,
                    format!("Carpeta {d}: «{}» y «{}» están desordenados en el índice", w[0].name.name, w[1].name.name),
                    json!({}),
                );
                break;
            }
        }
        let mut kept = Vec::new();
        for e in listing.entries {
            let (n, seq) = reference(e.reference);
            let target = files.get(&n);
            let ok = target.is_some_and(|t| t.sequence == seq);
            if !ok {
                stale_entries.push((*d, e.reference));
                f.push(
                    "NTFS_INDEX_STALE",
                    Severity::Critical,
                    ObjectType::Folder,
                    Some(*d),
                    None,
                    format!(
                        "Carpeta {d}: «{}» apunta al registro {n}, que {}",
                        e.name.name,
                        if target.is_some() { "se ha reutilizado para otro archivo" } else { "no está en uso" }
                    ),
                    json!({ "record": n }),
                );
                continue;
            }
            let t = target.expect("comprobado");
            let all_names = loaded.get(&n).map(|x| x.file_names()).unwrap_or_default();
            let matches = all_names.iter().any(|x| reference(x.parent).0 == *d && x.units == e.name.units);
            if !matches {
                f.push(
                    "NTFS_INDEX_NAME_MISMATCH",
                    Severity::Minor,
                    ObjectType::Folder,
                    Some(*d),
                    None,
                    format!("Carpeta {d}: el registro {n} no tiene el nombre «{}» en esta carpeta", e.name.name),
                    json!({ "record": n }),
                );
                bad_indexes.insert(*d);
            }
            if e.name.namespace != namespace::DOS {
                indexed.insert((*d, n, e.name.units.clone()));
                *refs.entry(n).or_default() += 1;
                kept.push(e);
            }
            let _ = t;
        }
        children.insert(*d, kept);
    }

    // ── Etapa 3: conectividad y enlaces ─────────────────────────────────────
    progress.phase("Conectividad");
    let mut missing_entries = Vec::new();
    let mut orphans = BTreeSet::new();
    let mut link_fixes = BTreeMap::new();
    for (n, info) in &files {
        if *n < sys::FIRST_USER && *n != sys::ROOT {
            continue;
        }
        for name in &info.names {
            let (p, pseq) = reference(name.parent);
            let parent_ok = files.get(&p).is_some_and(|x| x.is_dir && x.sequence == pseq);
            if !parent_ok {
                orphans.insert(*n);
                f.push(
                    "NTFS_PARENT_INVALID",
                    Severity::Critical,
                    ObjectType::File,
                    Some(*n),
                    None,
                    format!(
                        "«{}» (registro {n}) dice estar en el registro {p}, que no es una carpeta válida",
                        name.name
                    ),
                    json!({ "parent": p }),
                );
                continue;
            }
            if *n == sys::ROOT {
                continue;
            }
            if !indexed.contains(&(p, *n, name.units.clone())) {
                missing_entries.push((*n, name.clone()));
                f.push(
                    "NTFS_NOT_IN_INDEX",
                    Severity::Critical,
                    ObjectType::File,
                    Some(*n),
                    None,
                    format!("«{}» (registro {n}) no aparece en el índice de su carpeta {p}", name.name),
                    json!({ "parent": p }),
                );
            }
        }
        let count = info.name_attrs;
        if *n >= sys::FIRST_USER && info.links != count && count > 0 {
            link_fixes.insert(*n, count);
            f.push(
                "NTFS_LINK_COUNT",
                Severity::Minor,
                ObjectType::File,
                Some(*n),
                None,
                format!("Registro {n}: indica {} enlaces y tiene {count} nombres", info.links),
                json!({ "stored": info.links, "names": count }),
            );
        }
    }

    // ── Etapa 4: mapas de bits ──────────────────────────────────────────────
    progress.phase("Mapas de bits");
    let disk_bitmap = fs
        .file(sys::BITMAP)
        .and_then(|b| fs.read_data(&b, ""))
        .map(|b| Bitmap::from_bytes(&b, total))
        .map_err(FsError::Invalid)?;
    let (mut under, mut leak) = (0u64, 0u64);
    for c in 0..total {
        match (used_clusters.get(c), disk_bitmap.get(c)) {
            (true, false) => under += 1,
            (false, true) => leak += 1,
            _ => {}
        }
    }
    if under > 0 {
        f.push(
            "NTFS_BITMAP_UNDERALLOC",
            Severity::Critical,
            ObjectType::Bitmap,
            None,
            None,
            format!("{under} clústeres en uso figuran como libres en $Bitmap: se podrían sobrescribir"),
            json!({ "clusters": under }),
        );
    }
    if leak > 0 {
        f.push(
            "NTFS_BITMAP_LEAK",
            Severity::Minor,
            ObjectType::Bitmap,
            None,
            None,
            format!("{leak} clústeres libres figuran como ocupados en $Bitmap"),
            json!({ "clusters": leak }),
        );
    }
    let (mut r_under, mut r_leak) = (0u64, 0u64);
    for r in 0..records {
        match (used_records.get(r), mft_bitmap.get(r)) {
            (true, false) => r_under += 1,
            (false, true) => r_leak += 1,
            _ => {}
        }
    }
    if r_under > 0 {
        f.push(
            "NTFS_MFT_BITMAP_UNDERALLOC",
            Severity::Critical,
            ObjectType::Bitmap,
            None,
            None,
            format!("{r_under} registros en uso figuran como libres en el mapa de bits de la MFT"),
            json!({ "records": r_under }),
        );
    }
    if r_leak > 0 {
        f.push(
            "NTFS_MFT_BITMAP_LEAK",
            Severity::Minor,
            ObjectType::Bitmap,
            None,
            None,
            format!("{r_leak} registros libres figuran como ocupados en el mapa de bits de la MFT"),
            json!({ "records": r_leak }),
        );
    }

    let user_files = files.iter().filter(|(n, x)| **n >= sys::FIRST_USER && !x.is_dir).count() as u64;
    let user_dirs =
        files.iter().filter(|(n, x)| (**n >= sys::FIRST_USER || **n == sys::ROOT) && x.is_dir).count() as u64;
    let result = ScanResult {
        info: FsInfo {
            kind: FsKind::Ntfs,
            name: fs.volume_name.clone(),
            block_size: fs.boot.cluster_size,
            total_blocks: total,
            free_blocks: total - disk_bitmap.count().min(total),
            journaled: true,
            case_sensitive: false,
        },
        stats: ScanStats {
            nodes_total: used_records.count(),
            nodes_damaged: damaged_records.len() as u64,
            files: user_files,
            folders: user_dirs,
            fragmentation_pct: if user_files > 0 { 100.0 * fragmented as f32 / user_files as f32 } else { 0.0 },
        },
        findings: f.0,
    };
    Ok(NtfsScan {
        result,
        files,
        children,
        bad_indexes,
        stale_entries,
        missing_entries,
        orphans,
        damaged_records,
        used_clusters,
        used_records,
        link_fixes,
        logfile_active,
        volume_dirty,
    })
}

fn describe(e: &RecordError) -> String {
    match e {
        RecordError::NoSignature => "sin la firma FILE".into(),
        RecordError::MarkedBad => "marcado como dañado (BAAD)".into(),
        RecordError::Fixup(crate::mft::FixupError::Torn(i)) => format!("escritura partida en el tramo {i}"),
        RecordError::Fixup(_) => "cabecera de fixups no válida".into(),
        RecordError::Header(m) => m.clone(),
    }
}

impl NtfsScan {
    /// Árbol para las vistas: id = número de registro, padre = carpeta (raíz = 5).
    pub fn entries(&self) -> Vec<TreeEntry> {
        let mut out = vec![TreeEntry {
            id: sys::ROOT,
            parent: sys::ROOT,
            name: self.result.info.name.clone().unwrap_or_else(|| "\\".into()),
            is_folder: true,
            size_bytes: 0,
        }];
        for (d, kids) in &self.children {
            for e in kids {
                let (n, _) = reference(e.reference);
                if n == *d || (*d == sys::ROOT && (n < sys::FIRST_USER || e.name.name.starts_with('$'))) {
                    continue;
                }
                if let Some(info) = self.files.get(&n) {
                    out.push(TreeEntry {
                        id: n,
                        parent: *d,
                        name: e.name.name.clone(),
                        is_folder: info.is_dir,
                        size_bytes: info.size,
                    });
                }
            }
        }
        out
    }
}
