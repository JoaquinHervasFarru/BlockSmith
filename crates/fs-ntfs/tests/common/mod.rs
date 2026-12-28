//! Volúmenes NTFS de prueba: mkntfs y ntfs-3g (FUSE) como programas externos.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use blocksmith_fs_ntfs::attributes::namespace;
use blocksmith_fs_ntfs::mft::{reference, sys};
use blocksmith_fs_ntfs::Ntfs;

pub fn has(tool: &str) -> bool {
    Command::new("sh").arg("-c").arg(format!("command -v {tool}")).output().is_ok_and(|o| o.status.success())
}

/// ¿Se pueden montar volúmenes con ntfs-3g aquí? (root, FUSE y las herramientas).
pub fn can_mount() -> bool {
    has("mkntfs") && has("ntfs-3g") && has("python3") && Path::new("/dev/fuse").exists() && {
        let o = Command::new("id").arg("-u").output();
        o.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
    }
}

fn run(cmd: &str, args: &[&str]) {
    let o = Command::new(cmd).args(args).output().unwrap();
    assert!(
        o.status.success(),
        "{cmd} {args:?}: {}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
}

/// Volumen montado; al soltarlo se desmonta.
pub struct Mounted {
    pub dir: PathBuf,
}

impl Drop for Mounted {
    fn drop(&mut self) {
        let _ = Command::new("umount").arg(&self.dir).output();
    }
}

pub fn mkntfs(img: &Path, size_mb: u64, opts: &[&str]) {
    std::fs::File::create(img).unwrap().set_len(size_mb << 20).unwrap();
    let mut args = vec!["-q", "-F", "-f", "-L", "PRUEBA"];
    args.extend_from_slice(opts);
    args.push(img.to_str().unwrap());
    run("mkntfs", &args);
}

pub fn mount(img: &Path, at: &Path) -> Mounted {
    std::fs::create_dir_all(at).unwrap();
    run("ntfs-3g", &["-o", "compression,streams_interface=xattr", img.to_str().unwrap(), at.to_str().unwrap()]);
    Mounted { dir: at.to_path_buf() }
}

fn xattr(path: &Path, name: &str, hex_be: Option<u32>, value: Option<&str>) {
    let v = match (hex_be, value) {
        (Some(h), _) => format!("({h}).to_bytes(4,'big')"),
        (_, Some(s)) => format!("{s:?}.encode()"),
        _ => unreachable!(),
    };
    run("python3", &["-c", &format!("import os; os.setxattr({:?}, {name:?}, {v})", path.to_str().unwrap())]);
}

pub fn data(n: usize, seed: u32) -> Vec<u8> {
    let mut x = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

/// Llena el volumen montado con un árbol variado y devuelve lo esperado: ruta → contenido
/// (`None` para carpetas).
pub fn populate(root: &Path, cluster: usize) -> BTreeMap<String, Option<Vec<u8>>> {
    let mut want: BTreeMap<String, Option<Vec<u8>>> = BTreeMap::new();
    let file = |rel: &str, content: Vec<u8>, want: &mut BTreeMap<String, Option<Vec<u8>>>| {
        std::fs::write(root.join(rel), &content).unwrap();
        want.insert(format!("/{rel}"), Some(content));
    };
    for d in ["carpeta", "carpeta/a", "carpeta/a/b", "carpeta/a/b/c", "muchos", "comp", "vacía"] {
        std::fs::create_dir(root.join(d)).unwrap();
        want.insert(format!("/{d}"), None);
    }
    file("corto.txt", b"hola ntfs\n".to_vec(), &mut want);
    file("vacio.txt", vec![], &mut want);
    file("grande.bin", data(3_000_000, 1), &mut want);
    file("café ñandú 日本.txt", "unicode\n".into(), &mut want);
    file("Mayus.txt", b"M".to_vec(), &mut want);
    file("mayus.txt", b"m".to_vec(), &mut want);
    file("carpeta/a/b/c/profundo.txt", b"profundo".to_vec(), &mut want);
    for i in 0..800 {
        file(&format!("muchos/archivo-{i:05}.txt"), format!("archivo {i}\n").into_bytes(), &mut want);
    }
    // Archivos fragmentados: se amplían por turnos.
    let mut a = Vec::new();
    let mut b = Vec::new();
    for i in 0..40u32 {
        use std::io::Write;
        let (ca, cb) = (data(8192, 100 + i), data(8192, 200 + i));
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join("frag1.bin"))
            .unwrap()
            .write_all(&ca)
            .unwrap();
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join("frag2.bin"))
            .unwrap()
            .write_all(&cb)
            .unwrap();
        a.extend(ca);
        b.extend(cb);
    }
    want.insert("/frag1.bin".into(), Some(a));
    want.insert("/frag2.bin".into(), Some(b));
    // Tan fragmentados que su runlist no cabe en un registro: necesitan $ATTRIBUTE_LIST.
    // Se llena el espacio de archivos pequeños, se borra uno de cada dos y los grandes
    // se escriben en los huecos.
    std::fs::create_dir(root.join("relleno")).unwrap();
    for i in 0..1600 {
        std::fs::write(root.join(format!("relleno/r{i:05}")), data(4096, 9000 + i)).unwrap();
    }
    // El resto del espacio libre, ocupado hasta llenarse (se borra al final).
    {
        use std::io::Write;
        let mut f = std::fs::File::create(root.join("lleno.bin")).unwrap();
        let chunk = vec![0x55u8; 1 << 20];
        while f.write_all(&chunk).and_then(|_| f.sync_data()).is_ok() {}
        let mut small = vec![0x55u8; 4096];
        while f.write_all(&small).and_then(|_| f.sync_data()).is_ok() {
            small.truncate(4096);
        }
    }
    for i in (0..1600).step_by(2) {
        std::fs::remove_file(root.join(format!("relleno/r{i:05}"))).unwrap();
    }
    for i in (1..1600).step_by(2) {
        want.insert(format!("/relleno/r{i:05}"), Some(data(4096, 9000 + i)));
    }
    want.insert("/relleno".into(), None);
    let n = 350 * cluster.max(4096);
    let a = data(n, 31);
    let b = data(n, 32);
    std::fs::write(root.join("lista1.bin"), &a).unwrap();
    std::fs::write(root.join("lista2.bin"), &b).unwrap();
    std::fs::remove_file(root.join("lleno.bin")).unwrap();
    want.insert("/lista1.bin".into(), Some(a));
    want.insert("/lista2.bin".into(), Some(b));
    // Enlace duro.
    std::fs::hard_link(root.join("corto.txt"), root.join("carpeta/duro.txt")).unwrap();
    want.insert("/carpeta/duro.txt".into(), Some(b"hola ntfs\n".to_vec()));
    // Carpeta comprimida: lo que se cree dentro se comprime (LZNT1).
    xattr(&root.join("comp"), "system.ntfs_attrib_be", Some(0x800), None);
    file("comp/texto.txt", b"repetido una y otra vez ".repeat(8000), &mut want);
    file("comp/aleatorio.bin", data(200_000, 7), &mut want);
    let mut mixed = b"principio ".repeat(3000);
    mixed.extend(data(70_000, 9));
    mixed.extend(b"final ".repeat(5000));
    file("comp/mixto.bin", mixed, &mut want);
    // Disperso: 20 MB con 5 bytes en medio.
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = std::fs::File::create(root.join("disperso.bin")).unwrap();
        f.set_len(20_000_000).unwrap();
        f.seek(SeekFrom::Start(10_000_000)).unwrap();
        f.write_all(b"medio").unwrap();
        let mut v = vec![0u8; 20_000_000];
        v[10_000_000..10_000_005].copy_from_slice(b"medio");
        want.insert("/disperso.bin".into(), Some(v));
    }
    // Flujo alternativo.
    file("ads.txt", b"principal".to_vec(), &mut want);
    xattr(&root.join("ads.txt"), "user.secundario", None, Some("flujo alternativo"));
    // Enlace simbólico (punto de reanálisis).
    std::os::unix::fs::symlink("corto.txt", root.join("enlace")).unwrap();
    want
}

/// Recorre el volumen con BlockSmith: ruta → contenido (`None` para carpetas), sin los
/// archivos del sistema ni los nombres DOS, y sin leer los enlaces simbólicos.
pub fn walk(fs: &Ntfs, dir: u64, prefix: &str, out: &mut BTreeMap<String, Option<Vec<u8>>>, links: &mut Vec<String>) {
    let f = fs.file(dir).unwrap();
    let listing = fs.read_dir(&f);
    assert!(listing.problems.is_empty(), "{prefix}: {:?}", listing.problems);
    for e in listing.entries {
        if e.name.namespace == namespace::DOS {
            continue;
        }
        let (n, seq) = reference(e.reference);
        if dir == sys::ROOT && (n < sys::FIRST_USER || e.name.name.starts_with('$')) {
            continue;
        }
        let path = format!("{prefix}/{}", e.name.name);
        let child = fs.file(n).unwrap();
        assert_eq!(child.record.sequence, seq, "{path}: secuencia");
        if child.record.is_dir() {
            out.insert(path.clone(), None);
            walk(fs, n, &path, out, links);
        } else if !child.attrs(blocksmith_fs_ntfs::attributes::kind::REPARSE_POINT, "").is_empty() {
            links.push(path);
        } else {
            let content = fs.read_data(&child, "").unwrap();
            // ntfs-3g crea los enlaces simbólicos al estilo Interix: un archivo con esta firma.
            if content.starts_with(b"IntxLNK\x01") {
                links.push(path);
            } else {
                out.insert(path, Some(content));
            }
        }
    }
}

pub mod damage;
