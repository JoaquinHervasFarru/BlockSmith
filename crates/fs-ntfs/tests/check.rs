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
    use blocksmith_fs_ntfs::attributes::kind;
    use common::damage::*;
    if !can_mount() {
        eprintln!("sin ntfs-3g/FUSE o sin root: se omite");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let base = build(dir.path(), "base", &[], 48, 4096);
    type Damage = (&'static str, &'static str, Box<dyn Fn(&mut Vec<u8>)>);
    let damages: Vec<Damage> = vec![
        (
            "enlaces",
            "NTFS_LINK_COUNT",
            Box::new(|img| {
                let n = lookup(img, "/corto.txt");
                patch_record(img, n, |r| r[0x12..0x14].copy_from_slice(&5u16.to_le_bytes()));
            }),
        ),
        (
            "registro sin firma",
            "NTFS_RECORD_DAMAGED",
            Box::new(|img| {
                let n = lookup(img, "/carpeta/a/b/c/profundo.txt");
                let r = record_range(img, n);
                img[r.start..r.start + 4].copy_from_slice(b"XXXX");
            }),
        ),
        (
            "escritura partida",
            "NTFS_RECORD_DAMAGED",
            Box::new(|img| {
                let n = lookup(img, "/vacio.txt");
                let r = record_range(img, n);
                img[r.start + 1022] ^= 0xFF;
            }),
        ),
        (
            "clúster en uso marcado libre",
            "NTFS_BITMAP_UNDERALLOC",
            Box::new(|img| {
                let c = first_cluster(img, lookup(img, "/grande.bin"));
                flip_cluster_bit(img, c);
            }),
        ),
        (
            "clúster libre marcado en uso",
            "NTFS_BITMAP_LEAK",
            Box::new(|img| {
                let c = free_cluster(img);
                flip_cluster_bit(img, c);
            }),
        ),
        (
            "registro en uso marcado libre",
            "NTFS_MFT_BITMAP_UNDERALLOC",
            Box::new(|img| {
                let n = lookup(img, "/corto.txt");
                flip_record_bit(img, n);
            }),
        ),
        (
            "padre cambiado",
            "NTFS_NOT_IN_INDEX",
            Box::new(|img| {
                let n = lookup(img, "/carpeta/a/b/c/profundo.txt");
                patch_record(img, n, |r| {
                    let v = resident_value_offset(r, kind::FILE_NAME);
                    // Raíz (registro 5, secuencia 5).
                    r[v..v + 8].copy_from_slice(&(5u64 | 5u64 << 48).to_le_bytes());
                });
            }),
        ),
        (
            "secuencia cambiada",
            "NTFS_INDEX_STALE",
            Box::new(|img| {
                let n = lookup(img, "/corto.txt");
                patch_record(img, n, |r| {
                    let s = u16::from_le_bytes([r[0x10], r[0x11]]).wrapping_add(7);
                    r[0x10..0x12].copy_from_slice(&s.to_le_bytes());
                });
            }),
        ),
        (
            "clústeres compartidos",
            "NTFS_CLUSTER_DUPLICATE",
            Box::new(|img| {
                let (a, b) = (lookup(img, "/relleno/r00001"), lookup(img, "/relleno/r00003"));
                share_clusters(img, a, b);
            }),
        ),
        (
            "índice desordenado",
            "NTFS_INDEX_ORDER",
            Box::new(|img| {
                let d = lookup(img, "/muchos");
                scramble_index_entry(img, d, 3);
            }),
        ),
        (
            "$MFTMirr distinto",
            "NTFS_MFTMIRR",
            Box::new(|img| {
                let o = attr_byte_offset(img, 1, kind::DATA, "", 0x200);
                img[o] ^= 0x01;
            }),
        ),
        (
            "copia del arranque distinta",
            "NTFS_BOOT_BACKUP",
            Box::new(|img| {
                let n = img.len();
                img[n - 512 + 0x48] ^= 0xFF;
            }),
        ),
        (
            "volumen sucio",
            "NTFS_VOLUME_DIRTY",
            Box::new(|img| {
                patch_record(img, 3, |r| {
                    let v = resident_value_offset(r, kind::VOLUME_INFORMATION);
                    r[v + 0x0A] |= 0x01;
                });
            }),
        ),
    ];
    for (what, code, apply) in &damages {
        let mut img = base.clone();
        apply(&mut img);
        let s = scan(&img);
        let codes: Vec<&str> = s.result.findings.iter().map(|f| f.code.as_str()).collect();
        assert!(codes.contains(code), "{what}: se esperaba {code}, hay {:#?}", problems(&s));
        eprintln!("{what}: {codes:?}");
    }
}
