//! Lectura de volúmenes reales: BlockSmith debe ver exactamente el árbol de origen
//! (nombres, tipos, contenido, destinos de enlaces y enlaces duros) en ext2, ext3 y
//! varias configuraciones de ext4. Se omite si no hay e2fsprogs.
#![cfg(unix)]

mod common;

use std::collections::BTreeMap;
use std::process::Command;

use blocksmith_fs_ext4::inode::ino;
use blocksmith_fs_ext4::Ext4;
use blocksmith_io::RawImage;
use common::*;

#[test]
fn every_variant_reads_back_the_source_tree() {
    if !has("mkfs.ext4") || !has("e2fsck") {
        eprintln!("e2fsprogs no está instalado: se omite");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = source_tree(dir.path());
    let mut expected = BTreeMap::new();
    walk_source(&src, &src, &mut expected);
    let variants: &[(&str, &str, &[&str])] = &[
        ("ext4", "ext4", &[]),
        ("ext4-1k", "ext4", &["-b", "1024"]),
        ("ext4-sin-csum", "ext4", &["-O", "^metadata_csum,^64bit"]),
        ("ext4-inline", "ext4", &["-O", "inline_data"]),
        ("ext4-sin-extents", "ext4", &["-O", "^extent,^flex_bg,^64bit"]),
        ("ext3", "ext3", &[]),
        ("ext2", "ext2", &[]),
    ];
    for (name, kind, opts) in variants {
        let img = mkfs(dir.path(), name, kind, opts, &src, "48M");
        // Índices htree en las carpetas grandes, como en un sistema en uso.
        let o = Command::new("e2fsck").args(["-fyD"]).arg(&img).output().unwrap();
        assert!(o.status.code().unwrap_or(8) < 4, "{name}: e2fsck -fyD: {}", String::from_utf8_lossy(&o.stdout));
        let dev = RawImage::open(&img).unwrap();
        let fs = Ext4::open(&dev).unwrap().expect("ext");
        assert!(fs.sb.metadata_csum() == !opts.iter().any(|o| o.contains("^metadata_csum")) || *kind != "ext4");
        let mut got = BTreeMap::new();
        walk_ext4(&fs, ino::ROOT, "", &mut got);
        let g: BTreeMap<String, Node> = got.iter().map(|(k, (n, _))| (k.clone(), n.clone())).collect();
        let e: BTreeMap<String, Node> = expected.iter().map(|(k, (n, _))| (k.clone(), n.clone())).collect();
        let missing: Vec<&String> = e.keys().filter(|k| !g.contains_key(*k)).take(5).collect();
        let extra: Vec<&String> = g.keys().filter(|k| !e.contains_key(*k)).take(5).collect();
        assert!(missing.is_empty() && extra.is_empty(), "{name}: faltan {missing:?}, sobran {extra:?}");
        for (k, v) in &e {
            assert!(g[k] == *v, "{name}: {k} difiere");
        }
        // Enlaces duros: mismo inodo en ext4 si y solo si lo eran en el origen.
        assert_eq!(got["corto.txt"].1, got["a/duro.txt"].1, "{name}: enlace duro");
        assert_ne!(got["corto.txt"].1, got["bloque.bin"].1);
        // La carpeta con 1500 archivos tiene índice htree tras e2fsck -D (salvo ext2 sin dir_index).
        let muchos = fs.inode(got["muchos"].1).unwrap();
        if fs.sb.has_compat(blocksmith_fs_ext4::superblock::compat::DIR_INDEX) {
            assert!(muchos.has_flag(blocksmith_fs_ext4::inode::flags::INDEX), "{name}: «muchos» sin htree");
        }
        // Sumas: superbloque, descriptores e inodos.
        if fs.sb.metadata_csum() {
            assert_eq!(fs.sb.checksum, fs.sb.expected_checksum(), "{name}: suma del superbloque");
            for (k, (_, ino)) in &got {
                let i = fs.inode(*ino).unwrap();
                assert!(i.checksum_ok(fs.sb.csum_seed()), "{name}: suma del inodo de {k}");
            }
        }
        for (g, d) in fs.groups.iter().enumerate() {
            if let Some(c) = blocksmith_fs_ext4::groups::GroupDesc::expected_checksum(&fs.sb, g as u32, &d.raw) {
                assert_eq!(c, d.checksum, "{name}: suma del descriptor del grupo {g}");
            }
        }
    }
}
