//! BitLocker creado por el propio Windows (solo en la CI de Windows, y solo si el
//! runner tiene BitLocker): disco virtual → NTFS → manage-bde → BlockSmith lo
//! desbloquea con la clave de recuperación que generó Windows y debe ver el sector de
//! arranque NTFS original (que BitLocker guarda reubicado y cifrado).
#![cfg(windows)]

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use blocksmith_crypto_layers::{detect, Layer, Secret};
use blocksmith_io::{BlockDevice, RawImage, Slice};

/// Anotación visible en la ejecución de GitHub Actions. Se escribe directamente en la
/// salida estándar para que no la capture el arnés de tests.
fn notice(msg: &str) {
    use std::io::Write;
    let line = msg.replace('\n', " · ");
    let _ = writeln!(std::io::stdout(), "::notice title=BitLocker creado por Windows::{line}");
}

fn run(cmd: &str, args: &[&str]) -> (bool, String) {
    match Command::new(cmd).args(args).output() {
        Ok(o) => {
            (o.status.success(), String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr))
        }
        Err(e) => (false, e.to_string()),
    }
}

fn diskpart(dir: &Path, script: &str) -> String {
    let path = dir.join("diskpart.txt");
    std::fs::write(&path, script).unwrap();
    run("diskpart", &["/s", path.to_str().unwrap()]).1
}

/// Primera clave de recuperación (8 grupos de 6 dígitos) de un texto.
fn recovery_password(text: &str) -> Option<String> {
    text.split_whitespace()
        .find(|w| {
            let g: Vec<&str> = w.split('-').collect();
            g.len() == 8 && g.iter().all(|p| p.len() == 6 && p.bytes().all(|b| b.is_ascii_digit()))
        })
        .map(str::to_string)
}

#[test]
fn bitlocker_volume_made_by_windows() {
    if std::env::var_os("CI").is_none() {
        return;
    }
    let (ok, out) = run("manage-bde", &["-status"]);
    if !ok {
        notice(&format!(
            "BitLocker no está disponible en este Windows: se omite ({})",
            out.lines().next().unwrap_or("")
        ));
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let vhd = dir.path().join("bitlocker.vhd");
    let letter = "Q";
    let created = diskpart(
        dir.path(),
        &format!(
            "create vdisk file=\"{}\" maximum=96 type=fixed\nselect vdisk file=\"{0}\"\nattach vdisk\ncreate partition primary\nformat fs=ntfs quick label=BSTEST\nassign letter={letter}\n",
            vhd.display()
        ),
    );
    if !Path::new(&format!("{letter}:\\")).exists() {
        notice(&format!("no se pudo crear el disco virtual: se omite. {}", created.lines().last().unwrap_or("")));
        return;
    }
    std::fs::write(format!("{letter}:\\hola.txt"), "Hola desde Windows").unwrap();
    let (ok, out) =
        run("manage-bde", &["-on", &format!("{letter}:"), "-RecoveryPassword", "-UsedSpaceOnly", "-SkipHardwareTest"]);
    let rp = match recovery_password(&out) {
        Some(rp) if ok => rp,
        _ => {
            notice(&format!(
                "manage-bde no pudo cifrar el volumen: se omite. {}",
                out.lines().filter(|l| !l.trim().is_empty()).last().unwrap_or("")
            ));
            diskpart(dir.path(), &format!("select vdisk file=\"{}\"\ndetach vdisk\n", vhd.display()));
            return;
        }
    };
    // Espera a que termine el cifrado.
    let t0 = Instant::now();
    loop {
        let (_, status) = run("manage-bde", &["-status", &format!("{letter}:")]);
        if status.contains("100.0%") || status.contains("Fully Encrypted") || t0.elapsed() > Duration::from_secs(600) {
            println!("{status}");
            break;
        }
        std::thread::sleep(Duration::from_secs(3));
    }
    diskpart(dir.path(), &format!("select vdisk file=\"{}\"\ndetach vdisk\n", vhd.display()));

    // VHD fijo: el disco tal cual y un pie de 512 bytes. Partición MBR.
    let img = RawImage::open(&vhd).unwrap();
    let disk = Slice::new(&img, 0, img.len() - 512).unwrap();
    let mbr = disk.read_vec(0, 512).unwrap();
    let start = u32::from_le_bytes(mbr[454..458].try_into().unwrap()) as u64 * 512;
    let sectors = u32::from_le_bytes(mbr[458..462].try_into().unwrap()) as u64 * 512;
    let part = Slice::new(&disk, start, sectors).unwrap();
    let layer = detect(&part).unwrap().expect("BitLocker detectado en el volumen creado por Windows");
    let Layer::Bitlocker(ref h) = layer else { panic!("esquema inesperado") };
    println!("{:?}", layer.info());
    assert!(h.copies.iter().all(|c| c.ok), "{:?}", h.copies);
    assert!(layer.unlock(&part, &Secret::new("000011-000022-000033-000044-000055-000066-000077-000088")).is_err());
    let unlocked = layer.unlock(&part, &Secret::new(rp)).expect("desbloqueo con la clave de recuperación de Windows");
    let plain = unlocked.device(&part);
    let boot = plain.read_vec(0, 512).unwrap();
    assert_eq!(&boot[3..11], b"NTFS    ", "el sector de arranque NTFS descifrado");
    assert_eq!(&boot[510..512], &[0x55, 0xaa]);
    notice(&format!("volumen cifrado por manage-bde ({}) desbloqueado con su clave de recuperación; sector de arranque NTFS correcto", layer.info().cipher));
}
