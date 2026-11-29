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
