//! Reconstrucción: cada daño aplicado con debugfs se repara de forma que e2fsck -fn
//! da el volumen por sano, el análisis de BlockSmith no encuentra nada y no se pierde
//! ningún contenido (salvo en los daños que destruyen datos por sí mismos).
#![cfg(unix)]

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use blocksmith_fs_core::{Progress, Severity};
use blocksmith_fs_ext4::check::scan_volume;
use blocksmith_fs_ext4::inode::ino;
use blocksmith_fs_ext4::rebuild::plan_rebuild;
use blocksmith_fs_ext4::Ext4;
use blocksmith_io::{MemoryDevice, RawImage};
use common::*;

struct Quiet;
impl Progress for Quiet {
    fn phase(&mut self, _: &str) {}
    fn advance(&mut self, _: u64, _: u64) {}
    fn is_cancelled(&self) -> bool {
        false
    }
}

/// Contenidos de todos los archivos alcanzables (incluido /lost+found), contando repeticiones.
fn contents(img: &[u8]) -> BTreeMap<Vec<u8>, usize> {
    let dev = MemoryDevice::new(img.to_vec());
    let fs = Ext4::open(&dev).unwrap().unwrap();
    let mut out = BTreeMap::new();
    let mut stack = vec![ino::ROOT];
    let mut seen = std::collections::BTreeSet::new();
    while let Some(d) = stack.pop() {
        let i = fs.inode(d).unwrap();
        for e in fs.read_dir(&i).entries {
            if e.name == b"." || e.name == b".." || !seen.insert(e.inode) {
                continue;
            }
            let c = fs.inode(e.inode).unwrap();
            if c.is_dir() {
                stack.push(e.inode);
            } else if c.is_reg() {
                *out.entry(fs.read_file(&c).unwrap()).or_default() += 1;
            }
        }
    }
    out
}

fn first_block(img: &Path, path: &str) -> u64 {
    let dev = RawImage::open(img).unwrap();
    let fs = Ext4::open(&dev).unwrap().unwrap();
    let i = fs.inode(inode_of(img, path)).unwrap();
    fs.file_map(&i).runs[0].physical
}

fn rebuild(img: &[u8]) -> Vec<u8> {
    let dev = MemoryDevice::new(img.to_vec());
    let fs = Ext4::open(&dev).unwrap().unwrap();
    let scan = scan_volume(&fs, &mut Quiet).unwrap();
    let plan = plan_rebuild(&fs, &scan).unwrap_or_else(|e| panic!("plan: {e}"));
    let mut out = img.to_vec();
    blocksmith_rebuilder::apply_in_memory(&mut out, 0, img.len() as u64, &plan).unwrap();
    out
}

#[test]
fn every_damage_is_repaired() {
    if !has("mkfs.ext4") || !has("e2fsck") || !has("debugfs") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = source_tree(dir.path());
    let variants: &[(&str, &str, &[&str])] =
        &[("ext4", "ext4", &[]), ("ext4-1k", "ext4", &["-b", "1024"]), ("ext3", "ext3", &[])];
    for (variant, kind, opts) in variants {
        let base = mkfs(dir.path(), variant, kind, opts, &src, "48M");
        let o = Command::new("e2fsck").args(["-fyD"]).arg(&base).output().unwrap();
        assert!(o.status.code().unwrap_or(8) < 4);
        let original = contents(&std::fs::read(&base).unwrap());
        let ext4 = *kind == "ext4";
        // (descripción, órdenes, ¿destruye datos por sí mismo?)
        let mut damages: Vec<(&str, Vec<String>, bool)> = vec![
            ("enlaces", vec!["sif /corto.txt links_count 7".into()], false),
            ("i_blocks", vec!["sif /bloque.bin blocks 99".into()], false),
            ("huérfano", vec!["unlink /bloque.bin".into()], false),
            ("carpeta suelta", vec!["unlink /a/b".into()], false),
            (
                "dos huérfanos y una carpeta",
                vec![
                    "unlink /bloque.bin".into(),
                    "unlink /corto.txt".into(),
                    "unlink /a/duro.txt".into(),
                    "unlink /muchos".into(),
                ],
                false,
            ),
            ("entrada a inodo libre", vec!["clri /a/medio.bin".into()], true),
            ("bitmap: bloque ocupado libre", vec![format!("freeb {}", first_block(&base, "/a/medio.bin"))], false),
            ("bitmap: bloque libre ocupado", vec!["setb 30000".into()], false),
            ("bitmap: inodo en uso libre", vec!["freei /bloque.bin".into()], false),
            ("bitmap: inodo libre en uso", vec!["seti <9000>".into()], false),
            (
                "contadores",
                vec![
                    "ssv free_blocks_count 1234".into(),
                    "set_bg 0 free_blocks_count 3".into(),
                    "set_bg 0 checksum calc".into(),
                ],
                false,
            ),
            ("entrada rota", vec!["zap_block -f /a -o 4 -l 2 -p 0x01 0".into()], false),
            ("«..» equivocado", vec!["zap_block -f /a/b -o 12 -l 1 -p 0x0b 0".into()], false),
            ("índice htree dañado", vec!["zap_block -f /muchos -o 32 -l 2 -p 0xff 0".into()], false),
            // La segunda entrada del índice con hash 0: la primera hoja abarca menos de lo
            // que contiene (y, con metadata_csum, la suma de la raíz deja de cuadrar).
            ("índice htree: hojas desordenadas", vec!["zap_block -f /muchos -o 40 -l 4 -p 0 0".into()], false),
            ("índice htree: versión de hash", vec!["zap_block -f /muchos -o 28 -l 1 -p 0x7f 0".into()], false),
            (
                "bloque compartido",
                vec![format!(
                    "sif /a/medio.bin {} {}",
                    if ext4 { "block[5]" } else { "block[0]" },
                    first_block(&base, "/bloque.bin")
                )],
                true,
            ),
        ];
        if ext4 && opts.is_empty() {
            damages.push(("suma de un inodo", vec!["sif /corto.txt checksum 0xdead".into()], false));
        }
        for (what, cmds, lossy) in &damages {
            let img = dir.path().join(format!("{variant}-dañado.img"));
            std::fs::copy(&base, &img).unwrap();
            debugfs(&img, cmds);
            let damaged = std::fs::read(&img).unwrap();
            let fixed = rebuild(&damaged);
            let out = dir.path().join(format!("{variant}-reparado.img"));
            std::fs::write(&out, &fixed).unwrap();
            let (ok, report) = e2fsck_ok(&out);
            assert!(ok, "{variant}/{what}: e2fsck rechaza la reconstrucción:\n{report}");
            let dev = MemoryDevice::new(fixed.clone());
            let fs = Ext4::open(&dev).unwrap().unwrap();
            let again = scan_volume(&fs, &mut Quiet).unwrap();
            let left: Vec<String> = again
                .result
                .findings
                .iter()
                .filter(|f| f.severity != Severity::Cosmetic)
                .map(|f| format!("{}: {}", f.code, f.message))
                .collect();
            assert!(left.is_empty(), "{variant}/{what}: quedan hallazgos: {left:#?}");
            if what.starts_with("índice htree") {
                // El índice se rehace con sus hashes (no se convierte en carpeta lineal).
                let n = inode_of(&out, "/muchos");
                assert!(
                    fs.inode(n).unwrap().has_flag(blocksmith_fs_ext4::inode::flags::INDEX),
                    "{variant}/{what}: /muchos ya no tiene índice"
                );
            }
            if !lossy {
                let after = contents(&fixed);
                for (c, n) in &original {
                    assert!(
                        after.get(c).copied().unwrap_or(0) >= *n,
                        "{variant}/{what}: falta un contenido de {} bytes",
                        c.len()
                    );
                }
            }
        }
    }
}

/// Una carpeta tan grande que su índice necesita dos niveles (raíz y nodos intermedios):
/// al dañar la raíz, el índice se rehace también con dos niveles y e2fsck lo acepta.
#[test]
fn large_directory_gets_a_two_level_index() {
    if !has("mkfs.ext4") || !has("e2fsck") || !has("debugfs") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("grande");
    std::fs::create_dir_all(src.join("enorme")).unwrap();
    for i in 0..5000 {
        std::fs::write(src.join(format!("enorme/fichero-con-nombre-largo-{i:05}.txt")), b"").unwrap();
    }
    for (variant, opts) in [("1k", &["-b", "1024"][..]), ("1k-sin-csum", &["-b", "1024", "-O", "^metadata_csum"][..])] {
        let base = mkfs(dir.path(), variant, "ext4", opts, &src, "64M");
        let o = Command::new("e2fsck").args(["-fyD"]).arg(&base).output().unwrap();
        assert!(o.status.code().unwrap_or(8) < 4);
        let levels = |img: &Path| -> u8 {
            let o = Command::new("debugfs").args(["-R", "htree /enorme"]).arg(img).output().unwrap();
            let t = String::from_utf8_lossy(&o.stdout).to_string();
            t.lines().find_map(|l| l.trim().strip_prefix("Indirect levels: ")?.parse().ok()).unwrap_or(99)
        };
        assert_eq!(levels(&base), 1, "{variant}: e2fsck -D debería crear dos niveles");
        let img = dir.path().join(format!("{variant}-dañado.img"));
        std::fs::copy(&base, &img).unwrap();
        debugfs(&img, &["zap_block -f /enorme -o 32 -l 2 -p 0xff 0".to_string()]);
        let fixed = rebuild(&std::fs::read(&img).unwrap());
        let out = dir.path().join(format!("{variant}-reparado.img"));
        std::fs::write(&out, &fixed).unwrap();
        let (ok, report) = e2fsck_ok(&out);
        assert!(ok, "{variant}: e2fsck rechaza el índice rehecho:\n{report}");
        assert_eq!(levels(&out), 1, "{variant}: el índice rehecho tiene dos niveles");
        let dev = MemoryDevice::new(fixed);
        let fs = Ext4::open(&dev).unwrap().unwrap();
        let again = scan_volume(&fs, &mut Quiet).unwrap();
        let left: Vec<_> = again.result.findings.iter().filter(|f| f.severity != Severity::Cosmetic).collect();
        assert!(left.is_empty(), "{variant}: {left:#?}");
        let n = inode_of(&out, "/enorme");
        let names = fs.read_dir(&fs.inode(n).unwrap()).entries.len();
        assert_eq!(names, 5002, "{variant}: todas las entradas, más «.» y «..»");
    }
}

/// /lost+found con índice htree (llena de entradas): los huérfanos se añaden fuera de la
/// raíz del índice y el índice se rehace, en vez de romperse al insertar.
#[test]
fn orphans_go_into_an_indexed_lost_found() {
    if !has("mkfs.ext4") || !has("e2fsck") || !has("debugfs") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("lf");
    std::fs::create_dir_all(src.join("lost+found")).unwrap();
    std::fs::create_dir_all(src.join("datos")).unwrap();
    for i in 0..400 {
        std::fs::write(src.join(format!("lost+found/#recuperado-antes-{i:04}")), b"x").unwrap();
    }
    for i in 0..30 {
        std::fs::write(src.join(format!("datos/f{i}.txt")), format!("{i}")).unwrap();
    }
    let base = mkfs(dir.path(), "lf", "ext4", &[], &src, "32M");
    let o = Command::new("e2fsck").args(["-fyD"]).arg(&base).output().unwrap();
    assert!(o.status.code().unwrap_or(8) < 4);
    let lf = inode_of(&base, "/lost+found");
    let indexed = |img: &[u8]| {
        let dev = MemoryDevice::new(img.to_vec());
        let fs = Ext4::open(&dev).unwrap().unwrap();
        fs.inode(lf).unwrap().has_flag(blocksmith_fs_ext4::inode::flags::INDEX)
    };
    assert!(indexed(&std::fs::read(&base).unwrap()), "e2fsck -D debería indexar /lost+found");
    let img = dir.path().join("lf-dañado.img");
    std::fs::copy(&base, &img).unwrap();
    debugfs(&img, &(0..10).map(|i| format!("unlink /datos/f{i}.txt")).collect::<Vec<_>>());
    let fixed = rebuild(&std::fs::read(&img).unwrap());
    let out = dir.path().join("lf-reparado.img");
    std::fs::write(&out, &fixed).unwrap();
    let (ok, report) = e2fsck_ok(&out);
    assert!(ok, "e2fsck rechaza la reconstrucción:\n{report}");
    assert!(indexed(&fixed), "/lost+found conserva su índice");
    let dev = MemoryDevice::new(fixed);
    let fs = Ext4::open(&dev).unwrap().unwrap();
    let again = scan_volume(&fs, &mut Quiet).unwrap();
    let left: Vec<_> = again.result.findings.iter().filter(|f| f.severity != Severity::Cosmetic).collect();
    assert!(left.is_empty(), "{left:#?}");
    assert_eq!(fs.read_dir(&fs.inode(lf).unwrap()).entries.len(), 2 + 400 + 10);
}
