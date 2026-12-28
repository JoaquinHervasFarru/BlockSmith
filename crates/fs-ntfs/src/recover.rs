//! Recuperación de archivos: copia el contenido de un volumen NTFS (aunque esté dañado)
//! a una carpeta de otro disco, sin escribir nada en el volumen.
//!
//! Se copia el árbol que ve el análisis y, además, lo que encontró fuera de su sitio:
//! los nombres que faltaban en el índice de su carpeta y los huérfanos (en `found.000`).
//! Los archivos se copian por tramos, sin cargarlos enteros en memoria.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use blocksmith_fs_core::{FsError, FsResult, Progress, RecoverResult};

use crate::attributes::{attr_flags, kind, Body};
use crate::check::NtfsScan;
use crate::mft::{reference, sys};
use crate::volume::{runs_of, File, Ntfs};

/// Nombre válido en cualquier sistema de destino (Windows incluido).
fn safe_name(n: &str) -> String {
    let s: String = n.chars().map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c }).collect();
    let s = s.trim_end_matches(['.', ' ']).to_string();
    if s.is_empty() || s == "." || s == ".." {
        "_".into()
    } else {
        s
    }
}

/// Copia el flujo principal de un archivo a `out`. Devuelve los bytes copiados.
fn copy_file(fs: &Ntfs, f: &File, out: &mut std::fs::File) -> Result<u64, String> {
    let frags = f.attrs(kind::DATA, "");
    if frags.is_empty() {
        return Ok(0);
    }
    let first = frags.iter().find(|a| !matches!(a.body, Body::NonResident { start_vcn: s, .. } if s != 0));
    match first.map(|a| (&a.body, a.flags)) {
        Some((Body::NonResident { size, initialized, .. }, fl)) if fl & attr_flags::COMPRESSED == 0 => {
            if fl & attr_flags::ENCRYPTED != 0 {
                return Err("archivo cifrado con EFS".into());
            }
            let cs = fs.cluster_size();
            let (size, init) = (*size, *initialized);
            out.set_len(size).map_err(|e| e.to_string())?;
            let total = fs.boot.total_clusters();
            for r in runs_of(&frags) {
                let Some(lcn) = r.lcn else { continue };
                if lcn + r.len > total {
                    return Err("un tramo sale del volumen".into());
                }
                let mut done = 0u64;
                while done < r.len {
                    let pos = (r.vcn + done) * cs;
                    if pos >= init.min(size) {
                        break;
                    }
                    let n = (r.len - done).min((1 << 20) / cs).max(1);
                    let bytes = (n * cs).min(init.min(size) - pos);
                    let data = fs.dev.read_vec((lcn + done) * cs, bytes as usize).map_err(|e| e.to_string())?;
                    out.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
                    out.write_all(&data).map_err(|e| e.to_string())?;
                    done += n;
                }
            }
            Ok(size)
        }
        _ => {
            let data = fs.read_data(f, "")?;
            out.write_all(&data).map_err(|e| e.to_string())?;
            Ok(data.len() as u64)
        }
    }
}

/// Copia el volumen a `dest` (que debe existir y estar vacía o no existir).
pub fn recover(fs: &Ntfs, scan: &NtfsScan, dest: &Path, progress: &mut dyn Progress) -> FsResult<RecoverResult> {
    std::fs::create_dir_all(dest).map_err(|e| FsError::Invalid(format!("{}: {e}", dest.display())))?;
    // Hijos de cada carpeta: los del índice y los nombres que faltaban en él.
    let mut kids: BTreeMap<u64, Vec<(u64, String)>> = BTreeMap::new();
    for (d, entries) in &scan.children {
        for e in entries {
            let (n, _) = reference(e.reference);
            if n == *d || (*d == sys::ROOT && (n < sys::FIRST_USER || e.name.name.starts_with('$'))) {
                continue;
            }
            if scan.files.contains_key(&n) {
                kids.entry(*d).or_default().push((n, e.name.name.clone()));
            }
        }
    }
    for (n, name) in &scan.missing_entries {
        let (p, _) = reference(name.parent);
        if scan.files.get(&p).is_some_and(|x| x.is_dir) {
            kids.entry(p).or_default().push((*n, name.name.clone()));
        }
    }
    let orphan_dir = (!scan.orphans.is_empty()).then(|| dest.join("found.000"));
    let mut result = RecoverResult::default();
    let total = scan.files.values().filter(|x| !x.is_dir).count() as u64;
    let mut seen: BTreeSet<(u64, u64)> = BTreeSet::new();
    // (carpeta del volumen, carpeta de destino)
    let mut stack: Vec<(u64, PathBuf)> = vec![(sys::ROOT, dest.to_path_buf())];
    if let Some(o) = &orphan_dir {
        std::fs::create_dir_all(o).map_err(|e| FsError::Invalid(e.to_string()))?;
        for n in &scan.orphans {
            let name = scan.files[n].names.first().map(|x| x.name.clone()).unwrap_or_else(|| format!("#{n}"));
            kids.entry(u64::MAX).or_default().push((*n, name));
        }
        stack.push((u64::MAX, o.clone()));
    }
    let mut depth_guard = 0u64;
    while let Some((d, at)) = stack.pop() {
        depth_guard += 1;
        if depth_guard > 10_000_000 {
            break;
        }
        let mut used_names: BTreeSet<String> = BTreeSet::new();
        for (n, name) in kids.get(&d).cloned().unwrap_or_default() {
            if !seen.insert((d, n)) {
                continue;
            }
            let mut base = safe_name(&name);
            // Nombres que solo difieren en mayúsculas (o en caracteres no válidos al copiar).
            let mut k = 1;
            while !used_names.insert(base.to_lowercase()) {
                k += 1;
                base = format!("{} ({k})", safe_name(&name));
            }
            let path = at.join(&base);
            let Some(info) = scan.files.get(&n) else { continue };
            if info.is_dir {
                if let Err(e) = std::fs::create_dir_all(&path) {
                    result.failed.push(format!("{}: {e}", path.display()));
                    continue;
                }
                stack.push((n, path));
                continue;
            }
            if progress.is_cancelled() {
                return Err(FsError::Cancelled);
            }
            let copied = fs.file(n).and_then(|f| {
                let mut out = std::fs::File::create(&path).map_err(|e| e.to_string())?;
                copy_file(fs, &f, &mut out)
            });
            match copied {
                Ok(b) => {
                    result.files_copied += 1;
                    result.bytes_copied += b;
                }
                Err(e) => result.failed.push(format!("{}: {e}", path.display())),
            }
            progress.advance(result.files_copied, total);
        }
    }
    Ok(result)
}
