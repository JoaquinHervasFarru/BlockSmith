//! Lectura: volúmenes creados con mkntfs y llenados con ntfs-3g se leen de vuelta
//! exactos (carpetas grandes con bloques de índice, archivos residentes, fragmentados,
//! dispersos, comprimidos, enlaces duros, flujos alternativos y enlaces simbólicos), con
//! clústeres de 512 bytes, 4 KB y 64 KB.
#![cfg(unix)]

mod common;

use std::collections::BTreeMap;

use blocksmith_fs_ntfs::mft::sys;
use blocksmith_fs_ntfs::Ntfs;
use blocksmith_io::RawImage;
use common::*;

#[test]
fn every_variant_reads_back_the_source_tree() {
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
        let want = {
            let m = mount(&img, &dir.path().join(format!("m-{variant}")));
            populate(&m.dir, cluster)
        };
        let raw = RawImage::open(&img).unwrap();
        let fs = Ntfs::open(&raw).unwrap().expect("NTFS");
        assert_eq!(fs.volume_name.as_deref(), Some("PRUEBA"));
        assert_eq!(fs.version, (3, 1));
        let mut got = BTreeMap::new();
        let mut links = Vec::new();
        walk(&fs, sys::ROOT, "", &mut got, &mut links);
        let missing: Vec<_> = want.keys().filter(|k| !got.contains_key(*k)).collect();
        let extra: Vec<_> = got.keys().filter(|k| !want.contains_key(*k)).collect();
        assert!(missing.is_empty() && extra.is_empty(), "{variant}: faltan {missing:?}, sobran {extra:?}");
        for (path, content) in &want {
            assert!(got[path] == *content, "{variant}: {path} no coincide");
        }
        assert_eq!(links, vec!["/enlace".to_string()], "{variant}");
        // Flujo alternativo y enlace duro (dos nombres, un registro).
        let root = fs.file(sys::ROOT).unwrap();
        let find = |dir: &blocksmith_fs_ntfs::volume::File, name: &str| {
            fs.read_dir(dir).entries.into_iter().find(|e| e.name.name == name).map(|e| e.reference & 0xFFFF_FFFF_FFFF)
        };
        let ads = fs.file(find(&root, "ads.txt").unwrap()).unwrap();
        assert_eq!(fs.read_data(&ads, "secundario").unwrap(), b"flujo alternativo");
        let carpeta = fs.file(find(&root, "carpeta").unwrap()).unwrap();
        assert_eq!(find(&root, "corto.txt"), find(&carpeta, "duro.txt"), "{variant}: enlace duro");
        let c = fs.file(find(&root, "corto.txt").unwrap()).unwrap();
        assert_eq!(c.record.links, 2);
        // Con clústeres de 64 KB, ntfs-3g aún encuentra hueco contiguo (zona de la MFT).
        if variant != "64k" {
            let l = fs.file(find(&root, "lista1.bin").unwrap()).unwrap();
            assert!(!l.extensions.is_empty(), "{variant}: lista1.bin debería usar registros de extensión");
        }
        eprintln!("{variant}: {} entradas leídas, MFT de {} registros", got.len(), fs.record_count());
    }
}
