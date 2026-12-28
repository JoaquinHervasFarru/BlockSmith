//! Apertura de un volumen NTFS: la MFT, los archivos con sus atributos (también los que
//! están en registros de extensión), el contenido de los atributos y las carpetas.

use std::collections::{BTreeMap, HashSet};

use blocksmith_io::endian::le_u16;
use blocksmith_io::BlockDevice;

use crate::attributes::{attr_flags, kind, parse_attribute_list, utf16, Attribute, Body, FileName};
use crate::boot_sector::BootSector;
use crate::index_i30::{parse_block, parse_root, IndexEntry};
use crate::mft::{parse_record, reference, sys, FileRecord, RecordError};
use crate::runlist::Run;

pub struct Ntfs<'a> {
    pub dev: &'a dyn BlockDevice,
    pub boot: BootSector,
    /// Tramos de la propia MFT y su tamaño en bytes.
    pub mft_runs: Vec<Run>,
    pub mft_size: u64,
    /// Bytes inicializados de la MFT: los registros que quedan más allá están reservados
    /// (Windows los marca al ampliar la MFT antes de prepararlos).
    pub mft_initialized: u64,
    /// Tabla de mayúsculas del volumen ($UpCase), para comparar nombres.
    pub upcase: Vec<u16>,
    pub volume_name: Option<String>,
    pub version: (u8, u8),
    pub volume_flags: u16,
}

/// Archivo completo: registro base y todos sus atributos, estén en el registro que estén.
#[derive(Debug, Clone)]
pub struct File {
    pub record: FileRecord,
    /// (registro donde está, atributo)
    pub attributes: Vec<(u64, Attribute)>,
    pub extensions: Vec<u64>,
    pub problems: Vec<String>,
}

impl File {
    pub fn attrs(&self, k: u32, name: &str) -> Vec<&Attribute> {
        self.attributes.iter().filter(|(_, a)| a.kind == k && a.name == name).map(|(_, a)| a).collect()
    }
    pub fn file_names(&self) -> Vec<FileName> {
        self.attrs(kind::FILE_NAME, "").iter().filter_map(|a| a.value().and_then(FileName::parse)).collect()
    }
    /// Nombre preferido (Win32 o POSIX antes que DOS).
    pub fn best_name(&self) -> Option<FileName> {
        let mut names = self.file_names();
        names.sort_by_key(|n| n.namespace == crate::attributes::namespace::DOS);
        names.into_iter().next()
    }
}

/// Entrada de una carpeta.
#[derive(Debug, Clone)]
pub struct DirEntry {
    pub reference: u64,
    pub name: FileName,
}

#[derive(Debug, Clone, Default)]
pub struct DirRead {
    pub entries: Vec<DirEntry>,
    pub problems: Vec<String>,
}

fn ascii_upcase() -> Vec<u16> {
    (0..=0xFFFFu32).map(|c| if (b'a' as u32..=b'z' as u32).contains(&c) { (c - 32) as u16 } else { c as u16 }).collect()
}

impl<'a> Ntfs<'a> {
    /// Abre el volumen si el dispositivo empieza por un sector de arranque NTFS.
    pub fn open(dev: &'a dyn BlockDevice) -> Result<Option<Self>, String> {
        if dev.len() < 512 {
            return Ok(None);
        }
        let b = dev.read_vec(0, 512).map_err(|e| e.to_string())?;
        let Some(boot) = BootSector::parse(&b) else { return Ok(None) };
        let cs = boot.cluster_size as u64;
        if boot.mft_lcn >= boot.total_clusters() {
            return Err("la MFT está fuera del volumen".into());
        }
        // Registro 0 leído directamente; sus tramos de $DATA localizan el resto de la MFT.
        let raw = dev.read_vec(boot.mft_lcn * cs, boot.record_size as usize).map_err(|e| e.to_string())?;
        let r0 = parse_record(0, &raw).map_err(|e| format!("registro de la MFT ilegible: {e:?}"))?;
        let mut fs = Self {
            dev,
            boot,
            mft_runs: Vec::new(),
            mft_size: 0,
            mft_initialized: 0,
            upcase: ascii_upcase(),
            volume_name: None,
            version: (0, 0),
            volume_flags: 0,
        };
        let mut frags: Vec<Attribute> = r0.attrs(kind::DATA, "").cloned().collect();
        let first = frags.iter().find(|a| matches!(a.body, Body::NonResident { start_vcn: 0, .. }));
        let Some(Body::NonResident { size, initialized, .. }) = first.map(|a| &a.body) else {
            return Err("la MFT no tiene $DATA".into());
        };
        fs.mft_size = *size;
        fs.mft_initialized = *initialized;
        fs.mft_runs = runs_of(&frags.iter().collect::<Vec<_>>());
        // MFT fragmentada en registros de extensión (volúmenes muy grandes).
        if let Some(list) = r0.attrs(kind::ATTRIBUTE_LIST, "").next() {
            let value = fs.attr_value(list)?;
            for e in parse_attribute_list(&value) {
                let (n, _) = reference(e.record);
                if e.kind == kind::DATA && e.name.is_empty() && n != 0 {
                    let ext = fs.record(n).map_err(|e| format!("extensión de la MFT: {e:?}"))?;
                    frags.extend(ext.attrs(kind::DATA, "").cloned());
                    fs.mft_runs = runs_of(&frags.iter().collect::<Vec<_>>());
                }
            }
        }
        if let Ok(f) = fs.file(sys::UPCASE) {
            if let Ok(v) = fs.read_data(&f, "") {
                if v.len() >= 0x20000 {
                    fs.upcase = crate::attributes::u16s(&v[..0x20000]);
                }
            }
        }
        if let Ok(f) = fs.file(sys::VOLUME) {
            if let Some(v) = f.attrs(kind::VOLUME_NAME, "").first().and_then(|a| a.value()) {
                fs.volume_name = Some(utf16(v)).filter(|n| !n.is_empty());
            }
            if let Some(v) = f.attrs(kind::VOLUME_INFORMATION, "").first().and_then(|a| a.value()) {
                if v.len() >= 12 {
                    fs.version = (v[8], v[9]);
                    fs.volume_flags = le_u16(v, 0x0A);
                }
            }
        }
        Ok(Some(fs))
    }

    pub fn cluster_size(&self) -> u64 {
        self.boot.cluster_size as u64
    }
    pub fn record_size(&self) -> u64 {
        self.boot.record_size as u64
    }
    pub fn record_count(&self) -> u64 {
        self.mft_size / self.record_size()
    }

    /// Offset en bytes de un rango de la MFT (registro `n`), si está asignado.
    pub fn record_offset(&self, n: u64) -> Option<u64> {
        let pos = n.checked_mul(self.record_size())?;
        if pos + self.record_size() > self.mft_size {
            return None;
        }
        let cs = self.cluster_size();
        let vcn = pos / cs;
        let r = self.mft_runs.iter().find(|r| vcn >= r.vcn && vcn < r.vcn + r.len)?;
        Some((r.lcn? + vcn - r.vcn) * cs + pos % cs)
    }

    /// Bytes del registro tal cual están en el disco (con los fixups sin aplicar).
    pub fn raw_record(&self, n: u64) -> Result<Vec<u8>, String> {
        let rs = self.record_size();
        let cs = self.cluster_size();
        let mut out = Vec::with_capacity(rs as usize);
        // Un registro mayor que el clúster puede repartirse en tramos distintos.
        let mut pos = n * rs;
        while (out.len() as u64) < rs {
            let off = self.record_offset_at(pos).ok_or_else(|| format!("el registro {n} está fuera de la MFT"))?;
            let take = (rs - out.len() as u64).min(cs - pos % cs);
            out.extend(self.dev.read_vec(off, take as usize).map_err(|e| e.to_string())?);
            pos += take;
        }
        Ok(out)
    }

    fn record_offset_at(&self, pos: u64) -> Option<u64> {
        if pos >= self.mft_size {
            return None;
        }
        let cs = self.cluster_size();
        let vcn = pos / cs;
        let r = self.mft_runs.iter().find(|r| vcn >= r.vcn && vcn < r.vcn + r.len)?;
        Some((r.lcn? + vcn - r.vcn) * cs + pos % cs)
    }

    pub fn record(&self, n: u64) -> Result<FileRecord, RecordError> {
        let raw = self.raw_record(n).map_err(RecordError::Header)?;
        parse_record(n, &raw)
    }

    /// Archivo con todos sus atributos (sigue $ATTRIBUTE_LIST hasta los registros de extensión).
    pub fn file(&self, n: u64) -> Result<File, String> {
        let record = self.record(n).map_err(|e| format!("registro {n}: {e:?}"))?;
        Ok(self.file_from(record))
    }

    /// Igual que [`Ntfs::file`], a partir de un registro base ya leído.
    pub fn file_from(&self, record: FileRecord) -> File {
        let n = record.number;
        let mut attributes: Vec<(u64, Attribute)> = record.attributes.iter().map(|a| (n, a.clone())).collect();
        let mut extensions = Vec::new();
        let mut problems = record.problems.clone();
        if let Some(list) = record.attrs(kind::ATTRIBUTE_LIST, "").next().cloned() {
            match self.attr_value(&list) {
                Ok(v) => {
                    let mut loaded: BTreeMap<u64, FileRecord> = BTreeMap::new();
                    for e in parse_attribute_list(&v) {
                        let (r, seq) = reference(e.record);
                        if r == n {
                            continue;
                        }
                        if let std::collections::btree_map::Entry::Vacant(slot) = loaded.entry(r) {
                            match self.record(r) {
                                Ok(x) if x.sequence == seq && reference(x.base).0 == n => {
                                    slot.insert(x);
                                }
                                Ok(_) => {
                                    problems.push(format!("el registro de extensión {r} no pertenece al archivo"));
                                    continue;
                                }
                                Err(err) => {
                                    problems.push(format!("registro de extensión {r} ilegible: {err:?}"));
                                    continue;
                                }
                            }
                        }
                        let x = &loaded[&r];
                        match x.attributes.iter().find(|a| a.id == e.id && a.kind == e.kind) {
                            Some(a) => attributes.push((r, a.clone())),
                            None => problems.push(format!("falta el atributo {:#x} en la extensión {r}", e.kind)),
                        }
                    }
                    extensions = loaded.keys().copied().collect();
                }
                Err(e) => problems.push(format!("$ATTRIBUTE_LIST ilegible: {e}")),
            }
        }
        File { record, attributes, extensions, problems }
    }

    /// Valor completo de un atributo (residente o no) de un solo fragmento.
    pub fn attr_value(&self, a: &Attribute) -> Result<Vec<u8>, String> {
        self.read_fragments(&[a])
    }

    /// Contenido del flujo $DATA con ese nombre ("" = el principal).
    pub fn read_data(&self, f: &File, name: &str) -> Result<Vec<u8>, String> {
        let frags = f.attrs(kind::DATA, name);
        if frags.is_empty() {
            return Err(format!("el archivo {} no tiene el flujo «{name}»", f.record.number));
        }
        self.read_fragments(&frags)
    }

    /// Une los fragmentos de un atributo no residente y lee su contenido.
    pub fn read_fragments(&self, frags: &[&Attribute]) -> Result<Vec<u8>, String> {
        if let Some(v) = frags.iter().find_map(|a| a.value()) {
            return Ok(v.to_vec());
        }
        let first = frags
            .iter()
            .find(|a| matches!(a.body, Body::NonResident { start_vcn: 0, .. }))
            .ok_or("falta el primer fragmento del atributo")?;
        let Body::NonResident { size, initialized, compression_unit, .. } = first.body else { unreachable!() };
        if first.flags & attr_flags::ENCRYPTED != 0 {
            return Err("atributo cifrado con EFS".into());
        }
        let runs = runs_of(frags);
        let cs = self.cluster_size();
        let total = self.boot.total_clusters();
        if runs.iter().any(|r| r.lcn.is_some_and(|l| l + r.len > total)) {
            return Err("un tramo del atributo está fuera del volumen".into());
        }
        let read_vcns = |from: u64, n: u64| -> Result<Vec<u8>, String> {
            let mut out = vec![0u8; (n * cs) as usize];
            for r in &runs {
                let (s, e) = (r.vcn.max(from), (r.vcn + r.len).min(from + n));
                if s >= e {
                    continue;
                }
                if let Some(l) = r.lcn {
                    let data =
                        self.dev.read_vec((l + s - r.vcn) * cs, ((e - s) * cs) as usize).map_err(|e| e.to_string())?;
                    out[((s - from) * cs) as usize..((e - from) * cs) as usize].copy_from_slice(&data);
                }
            }
            Ok(out)
        };
        let clusters = size.div_ceil(cs);
        let mut out = if first.flags & attr_flags::COMPRESSED != 0 && compression_unit > 0 {
            // Por unidades de compresión: completa = sin comprimir; vacía = ceros; si no, LZNT1.
            let unit = 1u64 << compression_unit;
            let mut out = Vec::with_capacity((clusters * cs) as usize);
            let mut u = 0;
            while u < clusters {
                let allocated: u64 = runs
                    .iter()
                    .filter(|r| r.lcn.is_some())
                    .map(|r| (r.vcn + r.len).min(u + unit).saturating_sub(r.vcn.max(u)))
                    .sum();
                let raw = read_vcns(u, unit)?;
                if allocated >= unit {
                    out.extend(raw);
                } else if allocated == 0 {
                    out.extend(std::iter::repeat_n(0u8, (unit * cs) as usize));
                } else {
                    let mut d = crate::lznt1::decompress(&raw[..(allocated * cs) as usize], (unit * cs) as usize)?;
                    d.resize((unit * cs) as usize, 0);
                    out.extend(d);
                }
                u += unit;
            }
            out
        } else {
            read_vcns(0, clusters)?
        };
        out.truncate(size as usize);
        if initialized < size {
            out[initialized as usize..].fill(0);
        }
        Ok(out)
    }

    /// Entradas de una carpeta, en orden del índice (recorre todo el árbol B).
    pub fn read_dir(&self, f: &File) -> DirRead {
        let mut out = DirRead::default();
        let Some(root_attr) = f.attrs(kind::INDEX_ROOT, "$I30").first().copied() else {
            out.problems.push("la carpeta no tiene índice $I30".into());
            return out;
        };
        let root = match root_attr.value().ok_or("raíz no residente".to_string()).and_then(parse_root) {
            Ok(r) => r,
            Err(e) => {
                out.problems.push(format!("raíz del índice: {e}"));
                return out;
            }
        };
        let alloc = if root.node.entries.iter().any(|e| e.child_vcn.is_some()) {
            match self.read_fragments(&f.attrs(kind::INDEX_ALLOCATION, "$I30")) {
                Ok(v) => Some(v),
                Err(e) => {
                    out.problems.push(format!("bloques del índice: {e}"));
                    None
                }
            }
        } else {
            None
        };
        let bs = root.block_size as u64;
        let unit = if bs >= self.cluster_size() { self.cluster_size() } else { 512 };
        let mut seen = HashSet::new();
        self.walk(&root.node.entries, alloc.as_deref(), bs, unit, &mut seen, 0, &mut out);
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn walk(
        &self,
        entries: &[IndexEntry],
        alloc: Option<&[u8]>,
        bs: u64,
        unit: u64,
        seen: &mut HashSet<u64>,
        depth: u32,
        out: &mut DirRead,
    ) {
        for e in entries {
            if let Some(vcn) = e.child_vcn {
                match self.index_block(alloc, vcn, bs, unit) {
                    Ok(node) if depth < 32 && seen.insert(vcn) => {
                        self.walk(&node.entries, alloc, bs, unit, seen, depth + 1, out)
                    }
                    Ok(_) => out.problems.push(format!("el bloque de índice {vcn} aparece dos veces")),
                    Err(err) => out.problems.push(format!("bloque de índice {vcn}: {err}")),
                }
            }
            if !e.is_last() {
                match FileName::parse(&e.key) {
                    Some(name) => out.entries.push(DirEntry { reference: e.reference, name }),
                    None => out.problems.push("entrada de índice con un $FILE_NAME ilegible".into()),
                }
            }
        }
    }

    /// Bloque de índice `vcn` (con los fixups aplicados).
    pub fn index_block(
        &self,
        alloc: Option<&[u8]>,
        vcn: u64,
        bs: u64,
        unit: u64,
    ) -> Result<crate::index_i30::Node, String> {
        let alloc = alloc.ok_or("faltan los bloques del índice")?;
        let off = (vcn * unit) as usize;
        if off + bs as usize > alloc.len() {
            return Err("fuera de $INDEX_ALLOCATION".into());
        }
        let mut b = alloc[off..off + bs as usize].to_vec();
        crate::mft::apply_fixups(&mut b).map_err(|e| format!("{e:?}"))?;
        let (v, node) = parse_block(&b)?;
        if v != vcn {
            return Err(format!("dice ser el bloque {v}"));
        }
        Ok(node)
    }

    /// Compara dos nombres como el índice: sin distinguir mayúsculas (con $UpCase) y,
    /// si son iguales así, distinguiéndolas.
    pub fn collate(&self, a: &[u16], b: &[u16]) -> std::cmp::Ordering {
        let up = |c: u16| self.upcase.get(c as usize).copied().unwrap_or(c);
        a.iter().map(|c| up(*c)).cmp(b.iter().map(|c| up(*c))).then_with(|| a.cmp(b))
    }
}

/// Tramos de todos los fragmentos de un atributo, en orden de VCN.
pub fn runs_of(frags: &[&Attribute]) -> Vec<Run> {
    let mut runs: Vec<Run> = frags
        .iter()
        .filter_map(|a| match &a.body {
            Body::NonResident { runs, .. } => Some(runs.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    runs.sort_by_key(|r| r.vcn);
    runs
}
