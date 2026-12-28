//! Verificación: los volúmenes sanos no tienen hallazgos y cada daño se detecta con su
//! código. Los daños se hacen a mano sobre la imagen, con las mismas protecciones
//! (fixups) que escribiría NTFS, para que solo falle lo que se quiere romper.
#![cfg(unix)]

mod common;

use std::path::Path;

use blocksmith_fs_core::{Progress, Severity};
use blocksmith_fs_ntfs::check::{scan_volume, NtfsScan};
use blocksmith_fs_ntfs::Ntfs;
use blocksmith_io::MemoryDevice;
use common::*;

struct Quiet;
impl Progress for Quiet {
    fn phase(&mut self, _: &str) {}
    fn advance(&mut self, _: u64, _: u64) {}
    fn is_cancelled(&self) -> bool {
        false
    }
}

pub fn scan(img: &[u8]) -> NtfsScan {
    let dev = MemoryDevice::new(img.to_vec());
    let fs = Ntfs::open(&dev).unwrap().unwrap();
    scan_volume(&fs, &mut Quiet).unwrap()
}

pub fn problems(s: &NtfsScan) -> Vec<String> {
    s.result
        .findings
        .iter()
        .filter(|f| f.severity != Severity::Cosmetic)
        .map(|f| format!("{}: {}", f.code, f.message))
        .collect()
}

pub fn build(dir: &Path, name: &str, opts: &[&str], mb: u64, cluster: usize) -> Vec<u8> {
    let img = dir.join(format!("{name}.img"));
    mkntfs(&img, mb, opts);
    {
        let m = mount(&img, &dir.join(format!("m-{name}")));
        populate(&m.dir, cluster);
    }
    std::fs::read(&img).unwrap()
}

#[test]
fn healthy_volumes_have_no_findings() {
    if !can_mount() {
        eprintln!("sin ntfs-3g/FUSE o sin root: se omite");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    for (variant, opts, mb, cluster) in
        [("4k", &[][..], 48, 4096), ("512", &["-c", "512"][..], 48, 512), ("64k", &["-c", "65536"][..], 200, 65536)]
    {
        let img = build(dir.path(), variant, opts, mb, cluster);
        let s = scan(&img);
        let p = problems(&s);
        assert!(p.is_empty(), "{variant}: {p:#?}");
        // Y uno recién creado, vacío.
        let empty = dir.path().join(format!("{variant}-vacío.img"));
        mkntfs(&empty, mb, opts);
        let p = problems(&scan(&std::fs::read(&empty).unwrap()));
        assert!(p.is_empty(), "{variant} vacío: {p:#?}");
        eprintln!("{variant}: {} archivos, {} carpetas", s.result.stats.files, s.result.stats.folders);
    }
}

#[test]
fn each_damage_is_detected() {
    use common::damage::*;
    if !can_mount() {
        eprintln!("sin ntfs-3g/FUSE o sin root: se omite");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let base = build(dir.path(), "base", &[], 48, 4096);
    let damages = damages();
    for (what, code, _, apply) in &damages {
        let mut img = base.clone();
        apply(&mut img);
        let s = scan(&img);
        let codes: Vec<&str> = s.result.findings.iter().map(|f| f.code.as_str()).collect();
        assert!(codes.contains(code), "{what}: se esperaba {code}, hay {:#?}", problems(&s));
        eprintln!("{what}: {codes:?}");
    }
}
