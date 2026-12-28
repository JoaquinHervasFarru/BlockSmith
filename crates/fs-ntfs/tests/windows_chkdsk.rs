//! NTFS creado y comprobado por el propio Windows (solo en la CI de Windows, que corre
//! como administrador): disco virtual → format NTFS → archivos → BlockSmith no debe ver
//! problemas; después, cada daño se repara con BlockSmith y `chkdsk` (sin /f, solo
//! comprueba) debe dar el volumen por sano.
#![cfg(windows)]

#[path = "common/damage.rs"]
mod damage;

use std::path::Path;
use std::process::Command;

use blocksmith_fs_core::{Progress, Severity};
use blocksmith_fs_ntfs::check::scan_volume;
use blocksmith_fs_ntfs::rebuild::plan_rebuild;
use blocksmith_fs_ntfs::Ntfs;
use blocksmith_io::MemoryDevice;

struct Quiet;
impl Progress for Quiet {
    fn phase(&mut self, _: &str) {}
    fn advance(&mut self, _: u64, _: u64) {}
    fn is_cancelled(&self) -> bool {
        false
    }
}

const LETTER: &str = "R";

fn notice(msg: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stdout(), "::notice title=NTFS y chkdsk::{}", msg.replace('\n', " · "));
}

fn run(cmd: &str, args: &[&str]) -> (i32, String) {
    match Command::new(cmd).args(args).output() {
        Ok(o) => (
            o.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr),
        ),
        Err(e) => (-1, e.to_string()),
    }
}

fn diskpart(dir: &Path, script: &str) -> String {
    let p = dir.join("diskpart.txt");
    std::fs::write(&p, script).unwrap();
    run("diskpart", &["/s", p.to_str().unwrap()]).1
}

fn letter_present() -> bool {
    Path::new(&format!("{LETTER}:\\")).exists()
}

/// Conecta el disco virtual con la letra de prueba; falla si la letra ya estaba ocupada
/// (sería otro disco) o si no aparece.
fn attach(dir: &Path, vhd: &Path) {
    assert!(!letter_present(), "{LETTER}: sigue ocupada por otro disco antes de conectar {}", vhd.display());
    let out = diskpart(
        dir,
        &format!("select vdisk file=\"{}\"\nattach vdisk\nselect partition 1\nassign letter={LETTER}\n", vhd.display()),
    );
    for _ in 0..40 {
        if letter_present() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    panic!("{} no aparece como {LETTER}:\n{out}", vhd.display());
}

/// Desconecta el disco virtual y comprueba que la letra queda libre y el archivo suelto.
fn detach(dir: &Path, vhd: &Path) {
    let mut out = String::new();
    for _ in 0..10 {
        out = diskpart(dir, &format!("select vdisk file=\"{}\"\ndetach vdisk\n", vhd.display()));
        for _ in 0..20 {
            if !letter_present() && std::fs::OpenOptions::new().write(true).open(vhd).is_ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }
    panic!("no se pudo desconectar {}:\n{out}", vhd.display());
}

/// (inicio, longitud) de la primera partición MBR del disco virtual.
fn partition(disk: &[u8]) -> (usize, usize) {
    let s = u32::from_le_bytes(disk[454..458].try_into().unwrap()) as usize * 512;
    let n = u32::from_le_bytes(disk[458..462].try_into().unwrap()) as usize * 512;
    (s, n)
}

/// (sano, código de salida, línea del veredicto, final de la salida)
fn chkdsk(dir: &Path, vhd: &Path) -> (bool, i32, String, String) {
    attach(dir, vhd);
    let (code, out) = run("chkdsk", &[&format!("{LETTER}:")]);
    detach(dir, vhd);
    let clean = code == 0 && out.contains("found no problems");
    let verdict = out
        .lines()
        .find(|l| l.contains("found no problems") || l.contains("found problems") || l.contains("errors"))
        .unwrap_or("")
        .trim()
        .to_string();
    let tail = out.lines().filter(|l| !l.trim().is_empty()).rev().take(12).collect::<Vec<_>>().join("\n");
    (clean, code, verdict, tail)
}

fn populate(root: &Path) {
    let w = |rel: &str, data: &[u8]| {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, data).unwrap();
    };
    w("corto.txt", b"hola ntfs\n");
    w("vacio.txt", b"");
    w("grande.bin", &(0..3_000_000u32).map(|i| (i * 31 % 251) as u8).collect::<Vec<_>>());
    w("carpeta/a/b/c/profundo.txt", b"profundo");
    w("Nombre largo con espacios.txt", b"tiene nombre DOS");
    for i in 0..800 {
        w(&format!("muchos/archivo-{i:05}.txt"), format!("archivo {i}\n").as_bytes());
    }
    for i in 0..8 {
        w(&format!("relleno/r{i:05}"), &vec![i as u8 + 1; 4096]);
    }
    std::fs::hard_link(root.join("corto.txt"), root.join("carpeta/duro.txt")).unwrap();
}

#[test]
fn windows_volumes_and_chkdsk() {
    if std::env::var_os("CI").is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let vhd = dir.path().join("ntfs.vhd");
    diskpart(
        dir.path(),
        &format!(
            "create vdisk file=\"{}\" maximum=64 type=fixed\nselect vdisk file=\"{0}\"\nattach vdisk\ncreate partition primary\nformat fs=ntfs quick label=BSCHK\nassign letter={LETTER}\n",
            vhd.display()
        ),
    );
    let root = format!("{LETTER}:\\");
    if !Path::new(&root).exists() {
        notice("no se pudo crear el disco virtual: se omite");
        return;
    }
    // Nombres cortos (8.3), como en los volúmenes del sistema.
    run("fsutil", &["8dot3name", "set", &format!("{LETTER}:"), "0"]);
    populate(Path::new(&root));
    // Como «Quitar hardware de forma segura»: vaciar la caché y desmontar antes de soltar
    // el disco; si no, parte de los índices queda solo en el $LogFile de Windows.
    let (_, flush) =
        run("powershell", &["-NoProfile", "-Command", &format!("Write-VolumeCache -DriveLetter {LETTER}")]);
    let (_, dismount) = run("fsutil", &["volume", "dismount", &format!("{LETTER}:")]);
    notice(&format!("vaciado: {} · desmontaje: {}", flush.trim(), dismount.trim()));
    detach(dir.path(), &vhd);

    let disk = std::fs::read(&vhd).unwrap();
    let (start, len) = partition(&disk);
    let base = disk[start..start + len].to_vec();
    // 1. Un volumen hecho por Windows no tiene hallazgos.
    let scan_of = |img: &[u8]| {
        let dev = MemoryDevice::new(img.to_vec());
        let fs = Ntfs::open(&dev).unwrap().expect("NTFS");
        scan_volume(&fs, &mut Quiet).unwrap()
    };
    let s = scan_of(&base);
    let p: Vec<String> = s
        .result
        .findings
        .iter()
        .filter(|f| f.severity != Severity::Cosmetic)
        .map(|f| format!("{}: {} {}", f.code, f.message, f.details))
        .collect();
    assert!(p.is_empty(), "volumen de Windows con hallazgos: {p:#?}");
    let (ok, _, _, out) = chkdsk(dir.path(), &vhd);
    assert!(ok, "chkdsk no da por sano el volumen recién creado:\n{out}");
    notice(&format!("volumen de Windows: {} archivos, sin hallazgos de BlockSmith ni de chkdsk", s.result.stats.files));

    // 2. Cada daño: chkdsk lo ve y, tras reparar con BlockSmith, el volumen está sano.
    let mut failures = Vec::new();
    for (i, (what, code, _, apply)) in damage::damages().into_iter().enumerate() {
        let mut img = base.clone();
        apply(&mut img);
        let found = scan_of(&img).result.findings.iter().any(|f| f.code == code);
        assert!(found, "{what}: BlockSmith no detecta {code}");
        let damaged_vhd = dir.path().join(format!("dañado-{i}.vhd"));
        let mut d = disk.clone();
        d[start..start + len].copy_from_slice(&img);
        std::fs::write(&damaged_vhd, &d).unwrap();
        let (chk_clean, chk_code, chk_verdict, _) = chkdsk(dir.path(), &damaged_vhd);

        let dev = MemoryDevice::new(img.clone());
        let fs = Ntfs::open(&dev).unwrap().unwrap();
        let scan = scan_volume(&fs, &mut Quiet).unwrap();
        let plan = match plan_rebuild(&fs, &scan) {
            Ok(p) => p,
            Err(e) => {
                failures.push(format!("{what}: no hay plan ({e})"));
                continue;
            }
        };
        let mut fixed = img.clone();
        blocksmith_rebuilder::apply_in_memory(&mut fixed, 0, len as u64, &plan).unwrap();
        let repaired_vhd = dir.path().join(format!("reparado-{i}.vhd"));
        d[start..start + len].copy_from_slice(&fixed);
        std::fs::write(&repaired_vhd, &d).unwrap();
        let (clean, _, _, out) = chkdsk(dir.path(), &repaired_vhd);
        notice(&format!(
            "{what}: chkdsk {} el daño (código {chk_code}: {chk_verdict}); tras reparar con BlockSmith, {}",
            if chk_clean { "NO detecta" } else { "detecta" },
            if clean { "sano" } else { "con problemas" }
        ));
        if !clean {
            failures.push(format!("{what}: chkdsk tras la reparación:\n{out}"));
        }
        let _ = std::fs::remove_file(&damaged_vhd);
        let _ = std::fs::remove_file(&repaired_vhd);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
