//! Reparación de NTFS: plan de escrituras **en el sitio**, sin escribir nada todavía.
//!
//! - Índices de carpeta: se reconstruyen desde los $FILE_NAME de los archivos que dicen
//!   estar en cada carpeta (árbol B completo, con bloques `INDX` si no cabe en la raíz).
//!   Así desaparecen las entradas a registros borrados o reutilizados y vuelven las que
//!   faltaban.
//! - Archivos cuya carpeta no es válida: a una carpeta nueva `found.NNN` en la raíz.
//! - Clústeres compartidos: el segundo archivo recibe una copia propia.
//! - Registros ilegibles: se liberan (su contenido no se puede recuperar).
//! - Enlaces, $Bitmap, mapa de bits de la MFT, $MFTMirr, copia del sector de arranque y
//!   la marca de volumen sucio.
//!
//! $LogFile: su formato no es público, así que sus operaciones no se aplican; si no
//! indica un cierre limpio, al reparar se reinicia (como hacen chkdsk y ntfs-3g) para que
//! Windows no las reaplique encima de lo reparado.

use std::collections::{BTreeMap, BTreeSet};

use blocksmith_fs_core::{BlockWrite, DiffChange, DiffEntry, FsError, FsResult, RebuildPlan, TreeEntry, WritePhase};
use blocksmith_io::endian::{le_u16, le_u32};

use crate::attributes::{attr_flags, kind, namespace, Attribute, Body, FileName};
use crate::check::{Bitmap, NtfsScan};
use crate::mft::{flags as rflags, make_reference, protect, reference, sys};
use crate::runlist::Run;
use crate::volume::{runs_of, File, Ntfs};
use crate::write::{
    block_capacity, build_record, build_tree, index_block, index_root_value, non_resident, resident, Key,
};

fn err(m: impl Into<String>) -> FsError {
    FsError::Invalid(m.into())
}

/// Asignador de clústeres: solo los libres según el análisis y según $Bitmap.
struct Alloc {
    taken: Bitmap,
    allocated: Vec<Run>,
}

impl Alloc {
    /// `n` clústeres, en uno o varios tramos.
    fn take(&mut self, n: u64) -> Option<Vec<Run>> {
        let mut runs: Vec<Run> = Vec::new();
        let mut need = n;
        let mut c = 0u64;
        let total = self.taken.len();
        while need > 0 && c < total {
            if self.taken.get(c) {
                c += 1;
                continue;
            }
            let start = c;
            while c < total && !self.taken.get(c) && c - start < need {
                c += 1;
            }
            let len = c - start;
            for x in start..c {
                self.taken.set(x);
            }
            let vcn = runs.last().map(|r| r.vcn + r.len).unwrap_or(0);
            runs.push(Run { vcn, lcn: Some(start), len });
            need -= len;
        }
        if need > 0 {
            return None;
        }
        self.allocated.extend(runs.iter().copied());
        Some(runs)
    }
}

/// Escrituras de un tramo lógico de un atributo (`bytes` desde el VCN 0 de `runs`).
fn runs_writes(
    runs: &[Run],
    cs: u64,
    pos: u64,
    bytes: &[u8],
    phase: WritePhase,
    label: &str,
) -> FsResult<Vec<BlockWrite>> {
    let mut out = Vec::new();
    let mut done = 0u64;
    while done < bytes.len() as u64 {
        let p = pos + done;
        let vcn = p / cs;
        let r = runs
            .iter()
            .find(|r| vcn >= r.vcn && vcn < r.vcn + r.len)
            .ok_or_else(|| err(format!("{label}: posición {p} sin clúster asignado")))?;
        let lcn = r.lcn.ok_or_else(|| err(format!("{label}: tramo disperso")))?;
        let run_end = (r.vcn + r.len) * cs;
        let take = (run_end - p).min(bytes.len() as u64 - done);
        out.push(BlockWrite {
            offset: (lcn + vcn - r.vcn) * cs + p % cs,
            data: bytes[done as usize..(done + take) as usize].to_vec(),
            phase,
            label: label.into(),
        });
        done += take;
    }
    Ok(out)
}

/// Bytes crudos de un atributo dentro de un registro corregido.
fn raw_attr(rec: &[u8], a: &Attribute) -> Vec<u8> {
    rec[a.offset..a.offset + a.length].to_vec()
}

pub fn plan_rebuild(fs: &Ntfs, scan: &NtfsScan) -> FsResult<RebuildPlan> {
    let cs = fs.cluster_size();
    let rs = fs.record_size() as usize;
    let total = fs.boot.total_clusters();
    let records = fs.record_count();
    let disk_bitmap =
        fs.file(sys::BITMAP).and_then(|b| fs.read_data(&b, "")).map(|b| Bitmap::from_bytes(&b, total)).map_err(err)?;
    let mut taken = scan.used_clusters.clone();
    for c in 0..total {
        if disk_bitmap.get(c) {
            taken.set(c);
        }
    }
    let mut alloc = Alloc { taken, allocated: Vec::new() };
    let mut diff: Vec<DiffEntry> = Vec::new();
    let mut writes: Vec<BlockWrite> = Vec::new();
    // Registros modificados (sin fixups) y su fase.
    let mut recs: BTreeMap<u64, (WritePhase, Vec<u8>)> = BTreeMap::new();
    let mut used_records = scan.used_records.clone();
    let name_of = |n: u64| -> String {
        scan.files.get(&n).and_then(|f| f.names.first()).map(|x| x.name.clone()).unwrap_or_else(|| format!("#{n}"))
    };
    let load = |n: u64| fs.file(n).map_err(err);
    let fixed = |recs: &BTreeMap<u64, (WritePhase, Vec<u8>)>, f: &File| -> Vec<u8> {
        recs.get(&f.record.number).map(|(_, b)| b.clone()).unwrap_or_else(|| f.record.raw.clone())
    };

    // ── Registros ilegibles: se liberan ─────────────────────────────────────
    for n in &scan.damaged_records {
        used_records.clear(*n);
        diff.push(DiffEntry {
            object_id: *n,
            change: DiffChange::Dropped,
            old_path: None,
            new_path: None,
            is_folder: false,
            size_bytes: 0,
            note: Some(format!("registro {n} de la MFT ilegible: su contenido no se puede recuperar")),
        });
    }

    // ── Carpeta de recuperados para los archivos sin carpeta válida ─────────
    // (registro, secuencia, nombre)
    let mut found: Option<(u64, u16, String)> = None;
    // $FILE_NAME nuevos por archivo: (parent ref antigua, valor nuevo).
    let mut reparented: BTreeMap<u64, Vec<Vec<u8>>> = BTreeMap::new();
    if !scan.orphans.is_empty() {
        let root_names: BTreeSet<String> = scan
            .children
            .get(&sys::ROOT)
            .map(|k| k.iter().map(|e| e.name.name.to_lowercase()).collect())
            .unwrap_or_default();
        let name = (0..1000)
            .map(|i| format!("found.{i:03}"))
            .find(|n| !root_names.contains(n))
            .ok_or_else(|| err("no hay un nombre libre para la carpeta de recuperados"))?;
        let usable = fs.mft_initialized / rs as u64;
        let n = (24..records.min(usable))
            .find(|r| !used_records.get(*r) && !scan.damaged_records.contains(r))
            .ok_or(FsError::Unsupported("no queda ningún registro libre en la MFT para la carpeta de recuperados"))?;
        let old_seq = fs.record(n).map(|r| r.sequence).unwrap_or(0);
        let seq = if old_seq == 0 || old_seq == 0xFFFF { 1 } else { old_seq + 1 };
        found = Some((n, seq, name.clone()));
        used_records.set(n);
        let found_ref = make_reference(n, seq);
        for o in &scan.orphans {
            let f = load(*o)?;
            let mut values = Vec::new();
            for a in f.attrs(kind::FILE_NAME, "") {
                let mut v = a.value().unwrap_or_default().to_vec();
                if let Some(fname) = FileName::parse(&v) {
                    let (p, pseq) = reference(fname.parent);
                    if !scan.files.get(&p).is_some_and(|x| x.is_dir && x.sequence == pseq) {
                        v[0..8].copy_from_slice(&found_ref.to_le_bytes());
                    }
                }
                values.push(v);
            }
            reparented.insert(*o, values);
            diff.push(DiffEntry {
                object_id: *o,
                change: DiffChange::MovedToRecovered,
                old_path: None,
                new_path: Some(format!("\\{name}\\{}", name_of(*o))),
                is_folder: scan.files[o].is_dir,
                size_bytes: scan.files[o].size,
                note: Some("su carpeta no existe o no es válida".into()),
            });
        }
    }

    // $FILE_NAME (valor completo) de cada archivo, ya con los padres nuevos.
    let file_names = |n: u64| -> FsResult<Vec<Vec<u8>>> {
        if let Some(v) = reparented.get(&n) {
            return Ok(v.clone());
        }
        let f = load(n)?;
        Ok(f.attrs(kind::FILE_NAME, "").iter().filter_map(|a| a.value().map(|v| v.to_vec())).collect())
    };

    // ── Qué carpetas hay que reindexar ──────────────────────────────────────
    let mut to_index: BTreeSet<u64> = scan.bad_indexes.clone();
    for (d, _) in &scan.stale_entries {
        to_index.insert(*d);
    }
    for (_, name) in &scan.missing_entries {
        let (p, _) = reference(name.parent);
        if scan.files.get(&p).is_some_and(|x| x.is_dir) {
            to_index.insert(p);
        }
    }
    // La carpeta de recuperados es nueva y la raíz recibe su entrada: ambas se indexan.
    if let Some((fnum, _, _)) = &found {
        to_index.insert(*fnum);
        to_index.insert(sys::ROOT);
    }
    // Hijos de cada carpeta según los $FILE_NAME (también los nombres DOS y el «.» de la raíz).
    let mut kids: BTreeMap<u64, Vec<Key>> = BTreeMap::new();
    let seq_of = |n: u64| scan.files.get(&n).map(|f| f.sequence).unwrap_or(0);
    for (n, info) in &scan.files {
        let parents: BTreeSet<u64> = info.names.iter().map(|x| reference(x.parent).0).collect();
        let interesting = parents.iter().any(|p| to_index.contains(p)) || reparented.contains_key(n);
        if !interesting {
            continue;
        }
        for v in file_names(*n)? {
            let Some(fname) = FileName::parse(&v) else { continue };
            let (p, _) = reference(fname.parent);
            if to_index.contains(&p) {
                kids.entry(p).or_default().push(Key { reference: make_reference(*n, seq_of(*n)), file_name: v });
            }
        }
    }

    // ── Clústeres compartidos: copia propia para el registro de número mayor ─
    let mut shared: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
    for f in scan.result.findings.iter().filter(|f| f.code == "NTFS_CLUSTER_DUPLICATE") {
        if let Some(list) = f.details.get("records").and_then(|v| v.as_array()) {
            let rs: Vec<u64> = list.iter().filter_map(|v| v.as_u64()).collect();
            for r in rs.iter().skip(1) {
                shared.entry(*r).or_default().insert(rs[0]);
            }
        }
    }
    for b in shared.keys() {
        let f = load(*b)?;
        let data = f.attrs(kind::DATA, "");
        let [a] = data.as_slice() else {
            return Err(FsError::Unsupported("archivo con clústeres compartidos y $DATA en varios fragmentos"));
        };
        let Body::NonResident { size, allocated, .. } = a.body else { continue };
        if a.flags & (attr_flags::COMPRESSED | attr_flags::SPARSE | attr_flags::ENCRYPTED) != 0 {
            return Err(FsError::Unsupported("archivo comprimido o disperso con clústeres compartidos"));
        }
        let content = fs.read_data(&f, "").map_err(err)?;
        let clusters = allocated.div_ceil(cs);
        let runs =
            alloc.take(clusters).ok_or(FsError::Unsupported("no queda espacio para copiar los datos compartidos"))?;
        let mut padded = content.clone();
        padded.resize((clusters * cs) as usize, 0);
        writes.extend(runs_writes(&runs, cs, 0, &padded, WritePhase::Data, "datos copiados")?);
        let rec = fixed(&recs, &f);
        let mut attrs: Vec<(u32, String, Vec<u8>)> = f
            .record
            .attributes
            .iter()
            .filter(|x| !(x.kind == kind::DATA && x.name.is_empty()))
            .map(|x| (x.kind, x.name.clone(), raw_attr(&rec, x)))
            .collect();
        attrs.push((kind::DATA, String::new(), non_resident(kind::DATA, "", a.id, &runs, clusters * cs, size, size)));
        let nb = build_record(&rec, attrs, f.record.next_attr_id)
            .ok_or_else(|| err("la runlist nueva no cabe en el registro"))?;
        recs.insert(*b, (WritePhase::Commit, nb));
        diff.push(DiffEntry {
            object_id: *b,
            change: DiffChange::DataCloned,
            old_path: None,
            new_path: None,
            is_folder: false,
            size_bytes: size,
            note: Some("compartía clústeres con otro archivo: recibe una copia propia".into()),
        });
    }

    // ── Archivos movidos a la carpeta de recuperados: sus $FILE_NAME nuevos ──
    for (n, values) in &reparented {
        let f = load(*n)?;
        let rec = fixed(&recs, &f);
        let mut it = values.iter();
        let mut attrs: Vec<(u32, String, Vec<u8>)> = Vec::new();
        for x in &f.record.attributes {
            if x.kind == kind::FILE_NAME {
                let v = it.next().ok_or_else(|| err("$FILE_NAME de menos"))?;
                attrs.push((x.kind, String::new(), resident(kind::FILE_NAME, "", x.id, 0, true, v)));
            } else {
                attrs.push((x.kind, x.name.clone(), raw_attr(&rec, x)));
            }
        }
        let nb = build_record(&rec, attrs, f.record.next_attr_id).ok_or_else(|| err("el registro no cabe"))?;
        recs.insert(*n, (WritePhase::Commit, nb));
    }

    // ── Índices ─────────────────────────────────────────────────────────────
    let root_file = load(sys::ROOT)?;
    let root_ir = root_file
        .attrs(kind::INDEX_ROOT, "$I30")
        .first()
        .and_then(|a| a.value().map(|v| v.to_vec()))
        .ok_or_else(|| err("la raíz no tiene índice"))?;
    if let Some((fnum, fseq, fname)) = &found {
        // Registro nuevo de la carpeta de recuperados.
        let usa_count = rs / 512 + 1;
        let first = (0x30 + 2 * usa_count + 7) & !7;
        let mut rec = vec![0u8; rs];
        rec[0..4].copy_from_slice(b"FILE");
        rec[4..6].copy_from_slice(&0x30u16.to_le_bytes());
        rec[6..8].copy_from_slice(&(usa_count as u16).to_le_bytes());
        rec[0x10..0x12].copy_from_slice(&fseq.to_le_bytes());
        rec[0x12..0x14].copy_from_slice(&1u16.to_le_bytes());
        rec[0x14..0x16].copy_from_slice(&(first as u16).to_le_bytes());
        rec[0x16..0x18].copy_from_slice(&(rflags::IN_USE | rflags::DIRECTORY).to_le_bytes());
        rec[0x1C..0x20].copy_from_slice(&(rs as u32).to_le_bytes());
        rec[0x2C..0x30].copy_from_slice(&(*fnum as u32).to_le_bytes());
        // Plantilla: una carpeta de usuario (con security_id en $Secure) o, si no hay, la raíz.
        let template = scan
            .files
            .iter()
            .filter(|(n, x)| **n >= 24 && x.is_dir && !scan.orphans.contains(n))
            .find_map(|(n, _)| load(*n).ok())
            .unwrap_or_else(|| root_file.clone());
        let mut si = template
            .attrs(kind::STANDARD_INFORMATION, "")
            .first()
            .and_then(|a| a.value().map(|v| v.to_vec()))
            .ok_or_else(|| err("la raíz no tiene $STANDARD_INFORMATION"))?;
        // Fechas de la carpeta plantilla: así el plan es siempre el mismo (el que se revisó
        // y el que se recalcula justo antes de escribir).
        let now = u64::from_le_bytes(si[0..8].try_into().expect("8"));
        si[0x20..0x24].copy_from_slice(&0u32.to_le_bytes());
        if si.len() >= 0x48 {
            si[0x40..0x48].fill(0);
        }
        let units: Vec<u16> = fname.encode_utf16().collect();
        let mut fnv = vec![0u8; 0x42 + 2 * units.len()];
        fnv[0..8].copy_from_slice(&make_reference(sys::ROOT, root_file.record.sequence).to_le_bytes());
        for t in 0..4 {
            fnv[8 + 8 * t..16 + 8 * t].copy_from_slice(&now.to_le_bytes());
        }
        fnv[0x38..0x3C].copy_from_slice(&crate::attributes::FILE_ATTR_DIRECTORY.to_le_bytes());
        fnv[0x40] = units.len() as u8;
        fnv[0x41] = namespace::WIN32_AND_DOS;
        for (i, u) in units.iter().enumerate() {
            fnv[0x42 + 2 * i..0x44 + 2 * i].copy_from_slice(&u.to_le_bytes());
        }
        let empty_root = index_root_value(&root_ir, &crate::write::TreeNode { items: vec![], last_child: None });
        let mut attrs = vec![
            (kind::STANDARD_INFORMATION, String::new(), resident(kind::STANDARD_INFORMATION, "", 0, 0, false, &si)),
            (kind::FILE_NAME, String::new(), resident(kind::FILE_NAME, "", 1, 0, true, &fnv)),
            (kind::INDEX_ROOT, "$I30".to_string(), resident(kind::INDEX_ROOT, "$I30", 2, 0, false, &empty_root)),
        ];
        // Sin $Secure (o sin security_id), el descriptor de seguridad va en el propio registro:
        // se copia su contenido, nunca sus clústeres.
        if let Some(sd) = template.attrs(kind::SECURITY_DESCRIPTOR, "").first() {
            let value = fs.attr_value(sd).map_err(err)?;
            let res = resident(kind::SECURITY_DESCRIPTOR, "", 3, 0, false, &value);
            let mut with = attrs.clone();
            with.push((kind::SECURITY_DESCRIPTOR, String::new(), res));
            if build_record(&rec, with.clone(), 4).is_some() {
                attrs = with;
            } else {
                let clusters = (value.len() as u64).div_ceil(cs);
                let runs = alloc
                    .take(clusters)
                    .ok_or(FsError::Unsupported("no queda espacio para la carpeta de recuperados"))?;
                let mut padded = value.clone();
                padded.resize((clusters * cs) as usize, 0);
                writes.extend(runs_writes(&runs, cs, 0, &padded, WritePhase::Data, "descriptor de seguridad")?);
                let len = value.len() as u64;
                attrs.push((
                    kind::SECURITY_DESCRIPTOR,
                    String::new(),
                    non_resident(kind::SECURITY_DESCRIPTOR, "", 3, &runs, clusters * cs, len, len),
                ));
            }
        }
        let nb = build_record(&rec, attrs, 4).ok_or_else(|| err("la carpeta de recuperados no cabe en un registro"))?;
        recs.insert(*fnum, (WritePhase::Data, nb));
        kids.entry(sys::ROOT).or_default().push(Key { reference: make_reference(*fnum, *fseq), file_name: fnv });
    }
    // Contenido nuevo de cada carpeta reindexada (sin nombres DOS), para el árbol final.
    let mut new_children: BTreeMap<u64, Vec<(u64, FileName)>> = BTreeMap::new();
    for d in &to_index {
        let mut keys = kids.remove(d).unwrap_or_default();
        new_children.insert(
            *d,
            keys.iter()
                .filter_map(|k| FileName::parse(&k.file_name).map(|n| (reference(k.reference).0, n)))
                .filter(|(_, n)| n.namespace != namespace::DOS)
                .collect(),
        );
        keys.sort_by(|a, b| {
            let (x, y) = (FileName::parse(&a.file_name), FileName::parse(&b.file_name));
            match (x, y) {
                (Some(x), Some(y)) => fs.collate(&x.units, &y.units),
                _ => std::cmp::Ordering::Equal,
            }
        });
        keys.dedup_by(|a, b| a.reference == b.reference && a.file_name == b.file_name);
        let is_found = found.as_ref().is_some_and(|f| f.0 == *d);
        let (f, rec) = if is_found {
            let (_, b) = &recs[d];
            let r = crate::mft::parse_record(*d, &{
                let mut x = b.clone();
                protect(&mut x).map_err(|e| err(format!("{e:?}")))?;
                x
            })
            .map_err(|e| err(format!("{e:?}")))?;
            let file = File { record: r, attributes: vec![], extensions: vec![], problems: vec![] };
            (file, b.clone())
        } else {
            let f = load(*d)?;
            let rec = fixed(&recs, &f);
            (f, rec)
        };
        if !f.extensions.is_empty() {
            return Err(FsError::Unsupported("carpeta con atributos en registros de extensión"));
        }
        let attrs_here: Vec<Attribute> = f.record.attributes.clone();
        let ir = attrs_here
            .iter()
            .find(|a| a.kind == kind::INDEX_ROOT && a.name == "$I30")
            .ok_or_else(|| err(format!("la carpeta {d} no tiene $INDEX_ROOT")))?;
        let header = ir.value().ok_or_else(|| err("raíz no residente"))?.to_vec();
        let bs = le_u32(&header, 8) as u64;
        if bs == 0 || !bs.is_power_of_two() {
            return Err(err(format!("carpeta {d}: tamaño de bloque de índice imposible")));
        }
        let per = if bs >= cs { bs / cs } else { bs / 512 };
        let unit = if bs >= cs { cs } else { 512 };
        let others: usize = attrs_here
            .iter()
            .filter(|a| {
                !((a.kind == kind::INDEX_ROOT || a.kind == kind::INDEX_ALLOCATION || a.kind == kind::BITMAP)
                    && a.name == "$I30")
            })
            .map(|a| a.length)
            .sum();
        let first = le_u16(&rec, 0x14) as usize;
        // Sitio para la raíz: lo que queda en el registro, con margen para $INDEX_ALLOCATION y $BITMAP.
        let budget = rs.saturating_sub(first + others + 8 + 0x20 + 0x20 + 0x60 + 0x30);
        let tree = build_tree(keys.clone(), block_capacity(bs as usize), budget.max(24), per)
            .ok_or_else(|| err(format!("carpeta {d}: no se pudo construir el índice")))?;
        let n_blocks = tree.blocks.len() as u64;
        let old_ia = attrs_here.iter().find(|a| a.kind == kind::INDEX_ALLOCATION && a.name == "$I30");
        let old_bm = attrs_here.iter().find(|a| a.kind == kind::BITMAP && a.name == "$I30");
        let mut next_id = f.record.next_attr_id.max(if is_found { 4 } else { 0 });
        let mut new_id = || {
            let id = next_id;
            next_id += 1;
            id
        };
        let mut attrs: Vec<(u32, String, Vec<u8>)> = attrs_here
            .iter()
            .filter(|a| {
                !((a.kind == kind::INDEX_ROOT || a.kind == kind::INDEX_ALLOCATION || a.kind == kind::BITMAP)
                    && a.name == "$I30")
            })
            .map(|a| (a.kind, a.name.clone(), raw_attr(&rec, a)))
            .collect();
        attrs.push((
            kind::INDEX_ROOT,
            "$I30".into(),
            resident(kind::INDEX_ROOT, "$I30", ir.id, 0, false, &index_root_value(&header, &tree.root)),
        ));
        let mut ia_runs: Option<Vec<Run>> = None;
        if n_blocks > 0 {
            let need = (n_blocks * bs).div_ceil(cs);
            let mut runs: Vec<Run> = match old_ia {
                Some(a) => runs_of(&[a]).into_iter().filter(|r| r.lcn.is_some()).collect(),
                None => Vec::new(),
            };
            // Recortar o ampliar la asignación hasta lo justo.
            let mut have: u64 = 0;
            let mut trimmed = Vec::new();
            for r in runs.drain(..) {
                if have >= need {
                    break;
                }
                let len = r.len.min(need - have);
                trimmed.push(Run { vcn: have, lcn: r.lcn, len });
                have += len;
            }
            if have < need {
                for r in alloc.take(need - have).ok_or(FsError::Unsupported("no queda espacio para el índice"))? {
                    trimmed.push(Run { vcn: have, lcn: r.lcn, len: r.len });
                    have += r.len;
                }
            }
            let id = old_ia.map(|a| a.id).unwrap_or_else(&mut new_id);
            attrs.push((
                kind::INDEX_ALLOCATION,
                "$I30".into(),
                non_resident(kind::INDEX_ALLOCATION, "$I30", id, &trimmed, need * cs, n_blocks * bs, n_blocks * bs),
            ));
            let mut bits = vec![0u8; (n_blocks.div_ceil(8) as usize).div_ceil(8) * 8];
            for i in 0..n_blocks {
                bits[(i / 8) as usize] |= 1 << (i % 8);
            }
            let id = old_bm.map(|a| a.id).unwrap_or_else(&mut new_id);
            attrs.push((kind::BITMAP, "$I30".into(), resident(kind::BITMAP, "$I30", id, 0, false, &bits)));
            // Bloques nuevos: en clústeres libres (fase Data) o en los suyos (Commit).
            for (i, node) in tree.blocks.iter().enumerate() {
                let vcn = i as u64 * per;
                let mut b = index_block(node, vcn, bs as usize);
                protect(&mut b).map_err(|e| err(format!("{e:?}")))?;
                let pos = vcn * unit;
                let fresh = !old_ia.is_some_and(|a| {
                    runs_of(&[a]).iter().any(|r| (pos / cs) >= r.vcn && (pos / cs) < r.vcn + r.len && r.lcn.is_some())
                }) || is_found;
                let phase = if fresh { WritePhase::Data } else { WritePhase::Commit };
                writes.extend(runs_writes(&trimmed, cs, pos, &b, phase, "índice de carpeta")?);
            }
            ia_runs = Some(trimmed);
        }
        let _ = ia_runs;
        let nb = build_record(&rec, attrs, next_id)
            .ok_or_else(|| err(format!("carpeta {d}: el índice no cabe en su registro")))?;
        let phase = if is_found { WritePhase::Data } else { WritePhase::Commit };
        recs.insert(*d, (phase, nb));
    }

    // ── Enlaces ─────────────────────────────────────────────────────────────
    for (n, count) in &scan.link_fixes {
        let f = load(*n)?;
        let mut rec = fixed(&recs, &f);
        rec[0x12..0x14].copy_from_slice(&count.to_le_bytes());
        let phase = recs.get(n).map(|(p, _)| *p).unwrap_or(WritePhase::Commit);
        recs.insert(*n, (phase, rec));
        diff.push(DiffEntry {
            object_id: *n,
            change: DiffChange::ValenceFixed,
            old_path: None,
            new_path: None,
            is_folder: false,
            size_bytes: 0,
            note: Some(format!("enlaces: {} → {count}", scan.files[n].links)),
        });
    }

    // ── Volumen sucio: se limpia la marca ───────────────────────────────────
    if scan.volume_dirty {
        let f = load(sys::VOLUME)?;
        let mut rec = fixed(&recs, &f);
        if let Some(a) = f.attrs(kind::VOLUME_INFORMATION, "").first() {
            let vo = a.offset + le_u16(&rec, a.offset + 0x14) as usize;
            let fl = le_u16(&rec, vo + 0x0A) & !0x0001;
            rec[vo + 0x0A..vo + 0x0C].copy_from_slice(&fl.to_le_bytes());
            recs.insert(sys::VOLUME, (WritePhase::Finalize, rec));
        }
    }

    // ── Mapas de bits: se recalculan con el estado final ────────────────────
    let mut used = Bitmap::new(total);
    for n in 0..records {
        if !used_records.get(n) || scan.damaged_records.contains(&n) || (12..sys::FIRST_USER).contains(&n) {
            continue;
        }
        let file = match recs.get(&n) {
            Some((_, b)) => {
                let mut x = b.clone();
                protect(&mut x).map_err(|e| err(format!("{e:?}")))?;
                match crate::mft::parse_record(n, &x) {
                    Ok(r) => File {
                        attributes: r.attributes.iter().map(|a| (n, a.clone())).collect(),
                        record: r,
                        extensions: vec![],
                        problems: vec![],
                    },
                    Err(_) => continue,
                }
            }
            None => match fs.record(n) {
                Ok(r) if r.in_use() => fs.file_from(r),
                _ => continue,
            },
        };
        for (owner, a) in &file.attributes {
            if *owner != n && recs.contains_key(owner) {
                continue;
            }
            if let Body::NonResident { runs, .. } = &a.body {
                for r in runs {
                    if let Some(l) = r.lcn {
                        for c in l..(l + r.len).min(total) {
                            used.set(c);
                        }
                    }
                }
            }
        }
    }
    // $Bitmap
    let bf = load(sys::BITMAP)?;
    let mut bmp = fs.read_data(&bf, "").map_err(err)?;
    let before = bmp.clone();
    for c in 0..total {
        let (byte, bit) = ((c / 8) as usize, c % 8);
        if used.get(c) {
            bmp[byte] |= 1 << bit;
        } else {
            bmp[byte] &= !(1 << bit);
        }
    }
    let bruns = runs_of(&bf.attrs(kind::DATA, ""));
    let mut i = 0;
    while i < bmp.len() {
        if bmp[i] == before[i] {
            i += 1;
            continue;
        }
        let start = i;
        while i < bmp.len() && (bmp[i] != before[i] || i - start < 64) {
            i += 1;
        }
        writes.extend(runs_writes(&bruns, cs, start as u64, &bmp[start..i], WritePhase::Finalize, "$Bitmap")?);
    }
    // Mapa de bits de la MFT.
    let mft = load(sys::MFT)?;
    let mba = mft.attrs(kind::BITMAP, "");
    let mut mbits = fs.read_fragments(&mba).map_err(err)?;
    let mb_before = mbits.clone();
    for r in 0..records {
        let (byte, bit) = ((r / 8) as usize, r % 8);
        let on = used_records.get(r) && !scan.damaged_records.contains(&r);
        if on {
            mbits[byte] |= 1 << bit;
        } else {
            mbits[byte] &= !(1 << bit);
        }
    }
    if mbits != mb_before {
        match mba.first().map(|a| &a.body) {
            Some(Body::NonResident { .. }) => {
                let runs = runs_of(&mba);
                writes.extend(runs_writes(&runs, cs, 0, &mbits, WritePhase::Finalize, "mapa de bits de la MFT")?);
            }
            Some(Body::Resident { .. }) => {
                let a = mba[0];
                let mut rec = fixed(&recs, &mft);
                let vo = a.offset + le_u16(&rec, a.offset + 0x14) as usize;
                rec[vo..vo + mbits.len()].copy_from_slice(&mbits);
                recs.insert(sys::MFT, (WritePhase::Finalize, rec));
            }
            None => return Err(err("la MFT no tiene mapa de bits")),
        }
    }

    // ── Registros: fixups y posición; $MFTMirr con el estado final ──────────
    let mut protected: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
    for (n, (phase, b)) in &recs {
        let mut x = b.clone();
        protect(&mut x).map_err(|e| err(format!("{e:?}")))?;
        let runs = &fs.mft_runs;
        writes.extend(runs_writes(runs, cs, n * rs as u64, &x, *phase, &format!("registro {n} de la MFT"))?);
        protected.insert(*n, x);
    }
    let mirror = load(sys::MFTMIRR)?;
    let mruns = runs_of(&mirror.attrs(kind::DATA, ""));
    let mlen = mirror.attrs(kind::DATA, "").first().map(|a| a.size()).unwrap_or(0) / rs as u64;
    let have = fs.read_fragments(&mirror.attrs(kind::DATA, "")).map_err(err)?;
    for n in 0..mlen.min(records) {
        let want = match protected.get(&n) {
            Some(b) => b.clone(),
            None => fs.raw_record(n).map_err(err)?,
        };
        if have[n as usize * rs..(n as usize + 1) * rs] != want[..] {
            writes.extend(runs_writes(&mruns, cs, n * rs as u64, &want, WritePhase::Finalize, "$MFTMirr")?);
        }
    }
    // $LogFile sin cierre limpio: se reinicia (relleno de 0xFF, que Windows vuelve a
    // inicializar al montar), para que no se reaplique nada viejo encima de lo reparado.
    if scan.logfile_active && !writes.is_empty() {
        let lf = load(sys::LOGFILE)?;
        let frags = lf.attrs(kind::DATA, "");
        let size = frags.iter().find_map(|a| match a.body {
            Body::NonResident { start_vcn: 0, size, .. } => Some(size),
            _ => None,
        });
        if let Some(size) = size {
            let runs = runs_of(&frags);
            let chunk = 1u64 << 20;
            let mut pos = 0;
            while pos < size {
                let n = chunk.min(size - pos);
                writes.extend(runs_writes(&runs, cs, pos, &vec![0xFF; n as usize], WritePhase::Finalize, "$LogFile")?);
                pos += n;
            }
        }
    }
    // Copia del sector de arranque.
    let backup_at = fs.boot.backup_offset();
    if backup_at + 512 <= fs.dev.len() && fs.dev.read_vec(backup_at, 512)? != fs.boot.raw {
        writes.push(BlockWrite {
            offset: backup_at,
            data: fs.boot.raw.clone(),
            phase: WritePhase::Finalize,
            label: "copia del sector de arranque".into(),
        });
    }

    // ── Árbol resultante y cambios por elemento ─────────────────────────────
    let mut tree_after: Vec<TreeEntry> = scan
        .entries()
        .into_iter()
        .filter(|e| e.id == sys::ROOT || (!to_index.contains(&e.parent) && !scan.damaged_records.contains(&e.id)))
        .collect();
    let old: BTreeSet<(u64, u64, String)> = scan
        .children
        .iter()
        .flat_map(|(d, k)| k.iter().map(move |e| (*d, reference(e.reference).0, e.name.name.clone())))
        .collect();
    for (d, entries) in &new_children {
        for (n, name) in entries {
            if *n == *d || (*d == sys::ROOT && (*n < sys::FIRST_USER || name.name.starts_with('$'))) {
                continue;
            }
            let is_found = found.as_ref().is_some_and(|f| f.0 == *n);
            let info = scan.files.get(n);
            tree_after.push(TreeEntry {
                id: *n,
                parent: *d,
                name: name.name.clone(),
                is_folder: is_found || info.is_some_and(|x| x.is_dir),
                size_bytes: info.map(|x| x.size).unwrap_or(0),
            });
            if !is_found && !reparented.contains_key(n) && !old.contains(&(*d, *n, name.name.clone())) {
                diff.push(DiffEntry {
                    object_id: *n,
                    change: DiffChange::Recovered,
                    old_path: None,
                    new_path: Some(name.name.clone()),
                    is_folder: info.is_some_and(|x| x.is_dir),
                    size_bytes: info.map(|x| x.size).unwrap_or(0),
                    note: Some("no estaba en el índice de su carpeta: se vuelve a añadir".into()),
                });
            }
        }
    }
    for (d, n, name) in &old {
        if !to_index.contains(d) || (*d == sys::ROOT && (*n < sys::FIRST_USER || name.starts_with('$'))) || n == d {
            continue;
        }
        let still = new_children.get(d).is_some_and(|k| k.iter().any(|(m, x)| m == n && x.name == *name));
        if !still && !reparented.contains_key(n) {
            diff.push(DiffEntry {
                object_id: *n,
                change: DiffChange::Dropped,
                old_path: Some(name.clone()),
                new_path: None,
                is_folder: false,
                size_bytes: 0,
                note: Some(if scan.damaged_records.contains(n) {
                    "el registro del archivo es ilegible".into()
                } else {
                    "la entrada del índice no correspondía a ningún archivo con ese nombre".into()
                }),
            });
        }
    }
    let recovered =
        diff.iter().filter(|d| matches!(d.change, DiffChange::Recovered | DiffChange::MovedToRecovered)).count();
    let lost = scan.damaged_records.len();
    Ok(RebuildPlan {
        writes,
        diff,
        nodes_before: scan.result.stats.nodes_total,
        nodes_after: used_records.count() - scan.damaged_records.len() as u64,
        recovered_count: recovered as u64,
        lost_count: lost as u64,
        experimental: false,
        tree_after,
        root_id: sys::ROOT,
    })
}
