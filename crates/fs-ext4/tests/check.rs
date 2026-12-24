//! Verificación con volúmenes reales y daños aplicados con debugfs. e2fsck -fn hace
//! de juez independiente: en los volúmenes sanos ni él ni BlockSmith deben encontrar
//! nada, y cada daño lo deben detectar los dos.
#![cfg(unix)]

mod common;

use std::path::Path;
use std::process::Command;

use blocksmith_fs_core::{Progress, Severity};
use blocksmith_fs_ext4::check::{scan_volume, Ext4Scan};
use blocksmith_fs_ext4::Ext4;
use blocksmith_io::RawImage;
use common::*;

pub struct Quiet;
impl Progress for Quiet {
    fn phase(&mut self, _: &str) {}
    fn advance(&mut self, _: u64, _: u64) {}
    fn is_cancelled(&self) -> bool {
        false
    }
}

pub fn scan(img: &Path) -> Ext4Scan {
    let dev = RawImage::open(img).unwrap();
    let fs = Ext4::open(&dev).unwrap().unwrap();
    scan_volume(&fs, &mut Quiet).unwrap()
}

fn serious(s: &Ext4Scan) -> Vec<String> {
    s.result
        .findings
        .iter()
        .filter(|f| f.severity != Severity::Cosmetic)
        .map(|f| format!("{}: {}", f.code, f.message))
        .collect()
}

const VARIANTS: &[(&str, &str, &[&str])] = &[
    ("ext4", "ext4", &[]),
    ("ext4-1k", "ext4", &["-b", "1024"]),
    ("ext4-sin-csum", "ext4", &["-O", "^metadata_csum,^64bit"]),
    ("ext4-inline", "ext4", &["-O", "inline_data"]),
    ("ext4-sin-extents", "ext4", &["-O", "^extent,^flex_bg,^64bit"]),
    ("ext3", "ext3", &[]),
    ("ext2", "ext2", &[]),
];

#[test]
fn healthy_volumes_have_no_findings() {
    if !has("mkfs.ext4") || !has("e2fsck") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = source_tree(dir.path());
    for (name, kind, opts) in VARIANTS {
        let img = mkfs(dir.path(), name, kind, opts, &src, "48M");
        let o = Command::new("e2fsck").args(["-fyD"]).arg(&img).output().unwrap();
        assert!(o.status.code().unwrap_or(8) < 4);
        let (ok, out) = e2fsck_ok(&img);
        assert!(ok, "{name}: e2fsck no lo da por sano:\n{out}");
        let s = scan(&img);
        assert!(serious(&s).is_empty(), "{name}: {:#?}", serious(&s));
        assert!(s.result.stats.files >= 1500 && s.result.stats.folders >= 7, "{name}: {:?}", s.result.stats);
    }
}

/// Primer bloque físico de datos de un archivo.
fn first_block(img: &Path, path: &str) -> u64 {
    let dev = RawImage::open(img).unwrap();
    let fs = Ext4::open(&dev).unwrap().unwrap();
    let i = fs.inode(inode_of(img, path)).unwrap();
    fs.file_map(&i).runs[0].physical
}

/// Un bloque libre lejos de todo lo usado.
fn free_block(img: &Path) -> u64 {
    let s = scan(img);
    (1000..).find(|b| !s.used_blocks.get(*b)).unwrap()
}

/// (descripción, código esperado, órdenes de debugfs según la imagen)
type Damage = (&'static str, &'static str, Box<dyn Fn(&Path) -> Vec<String>>);

#[test]
fn each_damage_is_detected_by_blocksmith_and_e2fsck() {
    if !has("mkfs.ext4") || !has("e2fsck") || !has("debugfs") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = source_tree(dir.path());
    for (variant, kind, opts) in [("ext4", "ext4", &[][..]), ("ext3", "ext3", &[][..])] {
        let base = mkfs(dir.path(), variant, kind, opts, &src, "48M");
        // Índices htree en las carpetas grandes (mkfs -d no los crea).
        let o = std::process::Command::new("e2fsck").args(["-fyD"]).arg(&base).output().unwrap();
        assert!(o.status.code().unwrap_or(8) < 4);
        let damages: Vec<Damage> = vec![
            // La segunda entrada del índice con hash 0: en ext3 (sin metadata_csum) solo se ve
            // comprobando el hash de cada entrada contra la hoja que la contiene.
            (
                "índice htree: hoja equivocada",
                "EXT4_HTREE",
                Box::new(|_| vec!["zap_block -f /muchos -o 40 -l 4 -p 0 0".into()]),
            ),
            ("enlaces", "EXT4_LINK_COUNT", Box::new(|_| vec!["sif /corto.txt links_count 7".into()])),
            ("i_blocks", "EXT4_INODE_BLOCKS", Box::new(|_| vec!["sif /bloque.bin blocks 99".into()])),
            ("huérfano", "EXT4_UNATTACHED_INODE", Box::new(|_| vec!["unlink /bloque.bin".into()])),
            ("carpeta suelta", "EXT4_DIR_DISCONNECTED", Box::new(|_| vec!["unlink /a/b".into()])),
            ("entrada a inodo libre", "EXT4_DIR_UNUSED_INODE", Box::new(|_| vec!["clri /a/medio.bin".into()])),
            (
                "bloque ocupado marcado libre",
                "EXT4_BITMAP_BLOCK_UNDERALLOC",
                Box::new(|i| vec![format!("freeb {}", first_block(i, "/a/medio.bin"))]),
            ),
            (
                "bloque libre marcado ocupado",
                "EXT4_BITMAP_BLOCK_LEAK",
                Box::new(|i| vec![format!("setb {}", free_block(i))]),
            ),
            (
                "inodo en uso marcado libre",
                "EXT4_BITMAP_INODE_UNDERALLOC",
                Box::new(|_| vec!["freei /bloque.bin".into()]),
            ),
            ("inodo libre marcado en uso", "EXT4_BITMAP_INODE_LEAK", Box::new(|_| vec!["seti <9000>".into()])),
            ("contador del superbloque", "EXT4_FREE_COUNT", Box::new(|_| vec!["ssv free_blocks_count 1234".into()])),
            (
                "contador del grupo",
                "EXT4_GROUP_FREE_BLOCKS",
                Box::new(|_| vec!["set_bg 0 free_blocks_count 3".into(), "set_bg 0 checksum calc".into()]),
            ),
            ("entrada rota", "EXT4_DIR_ENTRY", Box::new(|_| vec!["zap_block -f /a -o 4 -l 2 -p 0x01 0".into()])),
            ("«..» equivocado", "EXT4_DIR_PARENT", Box::new(|_| vec!["zap_block -f /a/b -o 12 -l 1 -p 0x0b 0".into()])),
            (
                "bloque compartido",
                "EXT4_BLOCK_DUPLICATE",
                Box::new(move |i| {
                    let b = first_block(i, "/bloque.bin");
                    // Con extents, block[5] es el inicio físico del primer extent; sin ellos, block[0].
                    let field = if variant == "ext4" { "block[5]" } else { "block[0]" };
                    vec![format!("sif /a/medio.bin {field} {b}")]
                }),
            ),
        ];
        let mut damages = damages;
        if variant == "ext4" {
            damages.push((
                "suma de un inodo",
                "EXT4_INODE_CHECKSUM",
                Box::new(|_| vec!["sif /corto.txt checksum 0xdead".into()]),
            ));
        }
        for (what, code, cmds) in &damages {
            let img = dir.path().join(format!("{variant}-dañado.img"));
            std::fs::copy(&base, &img).unwrap();
            let c = cmds(&img);
            debugfs(&img, &c);
            let (clean, out) = e2fsck_ok(&img);
            // Detecta el daño si termina con error o propone algún cambio (los contadores
            // del superbloque los corrige sin considerarlos un error).
            let detected = !clean || out.contains("? no");
            assert!(detected, "{variant}/{what}: e2fsck no detecta el daño ({c:?})\n{out}");
            let s = scan(&img);
            let codes: Vec<&str> = s.result.findings.iter().map(|f| f.code.as_str()).collect();
            assert!(
                codes.contains(code),
                "{variant}/{what}: BlockSmith no detecta {code}; encontró {codes:?}\ne2fsck:\n{out}"
            );
        }
    }
}
