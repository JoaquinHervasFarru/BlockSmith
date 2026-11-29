//! Utilidades de las pruebas con volúmenes reales creados por mkfs.ext4 / e2fsprogs.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::os::unix::fs::{symlink, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use blocksmith_fs_ext4::inode::Inode;
use blocksmith_fs_ext4::Ext4;

pub fn has(tool: &str) -> bool {
    Command::new("sh").arg("-c").arg(format!("command -v {tool}")).output().is_ok_and(|o| o.status.success())
}

/// Árbol de origen variado: tamaños de 0 a varios MB, carpetas anidadas, una carpeta
/// con muchos archivos (htree), enlaces simbólicos cortos y largos, enlaces duros y
/// nombres Unicode.
pub fn source_tree(dir: &Path) -> PathBuf {
    let src = dir.join("origen");
    std::fs::create_dir_all(src.join("a/b/c/d")).unwrap();
    std::fs::create_dir_all(src.join("muchos")).unwrap();
    std::fs::create_dir_all(src.join("vacía")).unwrap();
    let data =
        |n: usize, seed: u8| -> Vec<u8> { (0..n).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect() };
    std::fs::write(src.join("vacio.txt"), b"").unwrap();
    std::fs::write(src.join("corto.txt"), b"hola ext4\n").unwrap();
    std::fs::write(src.join("bloque.bin"), data(4096, 1)).unwrap();
    std::fs::write(src.join("a/medio.bin"), data(200_000, 2)).unwrap();
    std::fs::write(src.join("a/b/c/d/grande.bin"), data(3_000_000, 3)).unwrap();
    std::fs::write(src.join("café ñandú 日本.txt"), "unicode\n").unwrap();
    for i in 0..1500 {
        std::fs::write(src.join(format!("muchos/archivo-{i:05}.txt")), format!("archivo {i}\n")).unwrap();
    }
    symlink("corto.txt", src.join("enlace-corto")).unwrap();
    symlink("a/b/c/d/".repeat(12) + "grande.bin", src.join("enlace-largo")).unwrap();
    std::fs::hard_link(src.join("corto.txt"), src.join("a/duro.txt")).unwrap();
    src
}

/// Crea un volumen con mkfs (sin montar nada) a partir de `src`.
pub fn mkfs(dir: &Path, name: &str, kind: &str, opts: &[&str], src: &Path, size: &str) -> PathBuf {
    let img = dir.join(format!("{name}.img"));
    let o = Command::new(format!("mkfs.{kind}"))
        .args(["-q", "-F"])
        .args(opts)
        .arg("-d")
        .arg(src)
        .arg(&img)
        .arg(size)
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "mkfs.{kind} {opts:?}: {}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    img
}

/// e2fsck sin modificar nada: (sano, salida).
pub fn e2fsck_ok(img: &Path) -> (bool, String) {
    let o = Command::new("e2fsck").args(["-fn"]).arg(img).output().unwrap();
    (o.status.success(), String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr))
}

/// Contenido del árbol tal como lo ve BlockSmith: ruta → (tipo, contenido o destino, inodo).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    Dir,
    File(Vec<u8>),
    Link(Vec<u8>),
}

pub fn walk_ext4(fs: &Ext4, ino: u32, prefix: &str, out: &mut BTreeMap<String, (Node, u32)>) {
    let inode = fs.inode(ino).unwrap();
    let d = fs.read_dir(&inode);
    assert!(d.errors.is_empty(), "{prefix}: {:?}", d.errors);
    for e in d.entries {
        let name = String::from_utf8(e.name.clone()).unwrap();
        if name == "." || name == ".." || (prefix.is_empty() && name == "lost+found") {
            continue;
        }
        let path = format!("{prefix}{name}");
        let child: Inode = fs.inode(e.inode).unwrap();
        if child.is_dir() {
            out.insert(path.clone(), (Node::Dir, e.inode));
            walk_ext4(fs, e.inode, &format!("{path}/"), out);
        } else if child.is_symlink() {
            out.insert(path, (Node::Link(fs.read_file(&child).unwrap()), e.inode));
        } else {
            out.insert(path, (Node::File(fs.read_file(&child).unwrap()), e.inode));
        }
    }
}

pub fn walk_source(root: &Path, dir: &Path, out: &mut BTreeMap<String, (Node, u64)>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let e = e.unwrap();
        let path = e.path();
        let rel = path.strip_prefix(root).unwrap().to_string_lossy().to_string();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        if meta.is_dir() {
            out.insert(rel, (Node::Dir, meta.ino()));
            walk_source(root, &path, out);
        } else if meta.file_type().is_symlink() {
            out.insert(
                rel,
                (Node::Link(std::fs::read_link(&path).unwrap().into_os_string().into_encoded_bytes()), meta.ino()),
            );
        } else {
            out.insert(rel, (Node::File(std::fs::read(&path).unwrap()), meta.ino()));
        }
    }
}

/// Aplica órdenes de debugfs (modo escritura) a una imagen.
pub fn debugfs(img: &Path, cmds: &[String]) {
    let script = img.with_extension("debugfs");
    std::fs::write(&script, cmds.join("\n") + "\n").unwrap();
    let o = Command::new("debugfs").arg("-w").arg("-f").arg(&script).arg(img).output().unwrap();
    assert!(o.status.success(), "debugfs {cmds:?}: {}", String::from_utf8_lossy(&o.stderr));
}

/// Inodo de una ruta según debugfs.
pub fn inode_of(img: &Path, path: &str) -> u32 {
    let o = Command::new("debugfs").arg("-R").arg(format!("stat {path}")).arg(img).output().unwrap();
    let text = String::from_utf8_lossy(&o.stdout);
    text.split_whitespace()
        .nth(1)
        .and_then(|w| w.trim_end_matches(':').parse().ok())
        .unwrap_or_else(|| panic!("{path}: {text}"))
}
