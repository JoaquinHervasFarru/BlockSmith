//! Reparación: cada daño se repara de forma que el análisis queda limpio, ntfs-3g monta
//! el volumen y lee todos los archivos, y no se pierde ningún contenido (salvo en los
//! daños que destruyen datos por sí mismos).
#![cfg(unix)]

mod common;

use std::collections::BTreeMap;
use std::path::Path;

use blocksmith_fs_core::{Progress, Severity};
use blocksmith_fs_ntfs::check::scan_volume;
use blocksmith_fs_ntfs::rebuild::plan_rebuild;
use blocksmith_fs_ntfs::Ntfs;
use blocksmith_io::MemoryDevice;
use common::damage::damages;
use common::*;

struct Quiet;
impl Progress for Quiet {
    fn phase(&mut self, _: &str) {}
    fn advance(&mut self, _: u64, _: u64) {}
    fn is_cancelled(&self) -> bool {
        false
    }
}

fn repair(img: &[u8]) -> Vec<u8> {
    let dev = MemoryDevice::new(img.to_vec());
    let fs = Ntfs::open(&dev).unwrap().unwrap();
    let scan = scan_volume(&fs, &mut Quiet).unwrap();
    let plan = plan_rebuild(&fs, &scan).unwrap_or_else(|e| panic!("plan: {e}"));
    let mut out = img.to_vec();
    blocksmith_rebuilder::apply_in_memory(&mut out, 0, img.len() as u64, &plan).unwrap();
    out
}

/// Contenidos de todos los archivos vistos a través de ntfs-3g (montado en solo lectura).
fn contents_via_ntfs3g(img: &Path, at: &Path) -> Vec<Vec<u8>> {
    std::fs::create_dir_all(at).unwrap();
    let o = std::process::Command::new("ntfs-3g").args(["-o", "ro"]).arg(img).arg(at).output().unwrap();
    assert!(o.status.success(), "ntfs-3g no monta el volumen reparado: {}", String::from_utf8_lossy(&o.stderr));
    let m = Mounted { dir: at.to_path_buf() };
    let mut out = Vec::new();
    let mut stack = vec![m.dir.clone()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap_or_else(|e| panic!("{}: {e}", d.display())) {
            let e = e.unwrap_or_else(|x| panic!("{}: {x}", d.display()));
            let t = e.file_type().unwrap();
            if t.is_dir() {
                stack.push(e.path());
            } else if t.is_file() {
                let c = std::fs::read(e.path()).unwrap_or_else(|x| panic!("{}: {x}", e.path().display()));
                if !c.starts_with(b"IntxLNK\x01") {
                    out.push(c);
                }
            }
        }
    }
    out.sort();
    out
}

#[test]
fn every_damage_is_repaired() {
    if !can_mount() {
        eprintln!("sin ntfs-3g/FUSE o sin root: se omite");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    for (variant, opts, mb, cluster) in
        [("4k", &[][..], 48, 4096), ("512", &["-c", "512"][..], 48, 512), ("64k", &["-c", "65536"][..], 200, 65536)]
    {
        let img = dir.path().join(format!("{variant}.img"));
        mkntfs(&img, mb, opts);
        let want: BTreeMap<String, Option<Vec<u8>>> = {
            let m = mount(&img, &dir.path().join(format!("m-{variant}")));
            populate(&m.dir, cluster)
        };
        let base = std::fs::read(&img).unwrap();
        let mut expected: Vec<Vec<u8>> = want.values().flatten().cloned().collect();
        expected.sort();
        for (what, _, lossy, apply) in &damages() {
            let what = format!("{variant}/{what}");
            let mut damaged = base.clone();
            apply(&mut damaged);
            let fixed = repair(&damaged);
            let dev = MemoryDevice::new(fixed.clone());
            let fs = Ntfs::open(&dev).unwrap().unwrap();
            let again = scan_volume(&fs, &mut Quiet).unwrap();
            let left: Vec<String> = again
                .result
                .findings
                .iter()
                .filter(|f| f.severity != Severity::Cosmetic)
                .map(|f| format!("{}: {}", f.code, f.message))
                .collect();
            assert!(left.is_empty(), "{what}: quedan hallazgos: {left:#?}");
            let out = dir.path().join("reparado.img");
            std::fs::write(&out, &fixed).unwrap();
            eprintln!("{what}: comprobando con ntfs-3g");
            let got = contents_via_ntfs3g(&out, &dir.path().join("r"));
            if *lossy {
                let missing = expected.iter().filter(|c| !got.contains(c)).count();
                assert!(missing <= 2, "{what}: faltan {missing} contenidos");
            } else {
                assert!(got == expected, "{what}: los contenidos no coinciden ({} y {})", got.len(), expected.len());
            }
            if what.ends_with("padre no válido") {
                // El huérfano está ahora en la carpeta de recuperados.
                let n = common::damage::lookup(&fixed, "/found.000/profundo.txt");
                assert!(n >= 16, "{what}");
            }
            eprintln!("{what}: reparado");
        }
    }
}
