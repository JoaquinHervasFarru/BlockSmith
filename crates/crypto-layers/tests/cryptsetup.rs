//! Interoperabilidad con cryptsetup: los volúmenes que cifra la herramienta oficial
//! (en frío, sin device-mapper) se desbloquean y se descifran byte a byte, y las
//! cabeceras que repara BlockSmith las vuelve a aceptar cryptsetup.
//! Si cryptsetup no está instalado, los tests se saltan.

use std::path::Path;
use std::process::Command;

use blocksmith_crypto_layers::{detect, luks, CryptoError, Layer, Secret};
use blocksmith_io::{BlockDevice, MemoryDevice, RawImage};

const PASS: &[u8] = "contraseña de prueba ñ".as_bytes();
const PLAIN_LEN: usize = 3 << 20;

fn has_cryptsetup() -> bool {
    Command::new("cryptsetup").arg("--version").output().is_ok_and(|o| o.status.success())
}

/// Ejecuta cryptsetup sin sus archivos de bloqueo: son archivos de prueba y en la CI
/// no se ejecuta como root (sin `--disable-locks`, el cifrado en frío no puede crear
/// el bloqueo en /run/cryptsetup y falla).
fn cryptsetup(args: &[&str]) {
    let o = Command::new("cryptsetup").arg("--disable-locks").args(args).output().unwrap();
    assert!(
        o.status.success(),
        "cryptsetup {args:?}: {}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
}

fn plaintext() -> Vec<u8> {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    (0..PLAIN_LEN)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// Crea un volumen cifrado por cryptsetup a partir de `plaintext()`.
fn make(dir: &Path, name: &str, extra: &[&str], luks1: bool) -> std::path::PathBuf {
    let img = dir.join(format!("{name}.img"));
    let mut data = plaintext();
    data.resize(PLAIN_LEN + (8 << 20), 0);
    std::fs::write(&img, &data).unwrap();
    let pass = dir.join("pass");
    std::fs::write(&pass, PASS).unwrap();
    let mut args = vec![
        "reencrypt",
        "--batch-mode",
        "--encrypt",
        "--type",
        "luks2",
        "--reduce-device-size",
        "8M",
        "--key-file",
        pass.to_str().unwrap(),
    ];
    if !extra.iter().any(|a| a.starts_with("--pbkdf")) {
        args.extend(["--pbkdf", "pbkdf2", "--pbkdf-force-iterations", "1000"]);
    }
    args.extend(extra);
    args.push(img.to_str().unwrap());
    cryptsetup(&args);
    if luks1 {
        cryptsetup(&["convert", "--batch-mode", "--type", "luks1", img.to_str().unwrap()]);
    }
    img
}

fn unlock_and_compare(img: &Path, what: &str) -> Layer {
    let dev = RawImage::open(img).unwrap();
    let layer = detect(&dev).unwrap().unwrap_or_else(|| panic!("{what}: no se detecta LUKS"));
    let info = layer.info();
    assert!(info.header_ok, "{what}: {info:?}");
    let unlocked = layer.unlock(&dev, &Secret::new(PASS)).unwrap_or_else(|e| panic!("{what}: {e}"));
    let plain = unlocked.device(&dev);
    assert!(plain.len() >= PLAIN_LEN as u64, "{what}: {} bytes descifrados", plain.len());
    let got = plain.read_vec(0, PLAIN_LEN).unwrap();
    assert!(got == plaintext(), "{what}: el contenido descifrado no coincide");
    assert!(
        matches!(layer.unlock(&dev, &Secret::new(*b"otra")), Err(CryptoError::WrongSecret)),
        "{what}: acepta un secreto incorrecto"
    );
    layer
}

#[test]
fn volumes_encrypted_by_cryptsetup_decrypt_exactly() {
    if !has_cryptsetup() {
        eprintln!("cryptsetup no está instalado: se omite");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let variants: &[(&str, &[&str], bool)] = &[
        ("luks2-xts512", &["--sector-size", "512"], false),
        ("luks2-xts4096", &["--sector-size", "4096"], false),
        ("luks2-aes128-xts", &["--key-size", "256", "--sector-size", "4096"], false),
        ("luks2-cbc-essiv", &["--cipher", "aes-cbc-essiv:sha256", "--key-size", "256", "--sector-size", "512"], false),
        ("luks2-sha512", &["--hash", "sha512"], false),
        (
            "luks2-argon2id",
            &[
                "--pbkdf",
                "argon2id",
                "--pbkdf-memory",
                "8192",
                "--pbkdf-force-iterations",
                "4",
                "--pbkdf-parallel",
                "2",
            ],
            false,
        ),
        ("luks2-argon2i", &["--pbkdf", "argon2i", "--pbkdf-memory", "4096", "--pbkdf-force-iterations", "4"], false),
        ("luks1-xts-sha1", &["--hash", "sha1", "--sector-size", "512"], true),
        (
            "luks1-cbc-essiv",
            &["--cipher", "aes-cbc-essiv:sha256", "--key-size", "256", "--hash", "sha256", "--sector-size", "512"],
            true,
        ),
    ];
    for (name, extra, luks1) in variants {
        let img = make(dir.path(), name, extra, *luks1);
        let layer = unlock_and_compare(&img, name);
        let info = layer.info();
        let expected = if *luks1 { "luks1" } else { "luks2" };
        assert_eq!(serde_json::to_value(info.scheme).unwrap(), expected, "{name}");
        if !luks1 {
            assert!(info.backup_headers_ok, "{name}: {info:?}");
        }
    }
}

#[test]
fn key_files_and_extra_keyslots() {
    if !has_cryptsetup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let img = make(dir.path(), "keyfile", &[], false);
    let keyfile = dir.path().join("clave.bin");
    let key: Vec<u8> = (0..4096u32).map(|i| (i * 37 % 256) as u8).collect();
    std::fs::write(&keyfile, &key).unwrap();
    cryptsetup(&[
        "luksAddKey",
        "--batch-mode",
        "--pbkdf",
        "pbkdf2",
        "--pbkdf-force-iterations",
        "1000",
        "--key-file",
        dir.path().join("pass").to_str().unwrap(),
        img.to_str().unwrap(),
        keyfile.to_str().unwrap(),
    ]);
    let dev = RawImage::open(&img).unwrap();
    let layer = detect(&dev).unwrap().unwrap();
    assert_eq!(layer.info().keyslots, 2);
    let unlocked = layer.unlock(&dev, &Secret::new(key)).unwrap();
    assert!(unlocked.device(&dev).read_vec(0, PLAIN_LEN).unwrap() == plaintext());
}

/// Daña la copia primaria de la cabecera LUKS2: el volumen se sigue desbloqueando con
/// la secundaria, la reparación deja la primaria idéntica a la original y cryptsetup
/// vuelve a aceptarla.
#[test]
fn damaged_luks2_header_is_repaired_from_the_other_copy() {
    if !has_cryptsetup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let img = make(dir.path(), "repair", &[], false);
    let original = std::fs::read(&img).unwrap();
    for (damage_at, what) in [(0usize, "primaria"), (16384, "secundaria")] {
        let mut bytes = original.clone();
        bytes[damage_at + 600..damage_at + 700].fill(0x55);
        let dev = MemoryDevice::new(bytes.clone());
        let layer = detect(&dev).unwrap().expect("se detecta con una sola copia sana");
        let info = layer.info();
        let bad: Vec<&str> = info.copies.iter().filter(|c| !c.ok).map(|c| c.label.as_str()).collect();
        assert_eq!(bad.len(), 1, "{what}: {info:?}");
        let unlocked = layer.unlock(&dev, &Secret::new(PASS)).unwrap();
        assert!(unlocked.device(&dev).read_vec(0, PLAIN_LEN).unwrap() == plaintext());

        let writes = layer.repair_writes().expect("hay reparación");
        for (o, d) in &writes {
            bytes[*o as usize..*o as usize + d.len()].copy_from_slice(d);
        }
        // Igual que la original salvo la sal propia de la copia y su suma de comprobación.
        let differs: Vec<usize> = (0..bytes.len()).filter(|i| bytes[*i] != original[*i]).collect();
        let copy = damage_at;
        assert!(
            differs.iter().all(|i| (copy + 104..copy + 168).contains(i) || (copy + 448..copy + 512).contains(i)),
            "{what}: la reparación cambia algo más que la sal y la suma: {:?}",
            &differs[..differs.len().min(10)]
        );
        // Con la otra copia destruida, cryptsetup solo puede usar la reparada.
        let mut only_repaired = bytes.clone();
        let other = if damage_at == 0 { 16384 } else { 0 };
        only_repaired[other..other + 4096].fill(0);
        let repaired = dir.path().join(format!("reparada-{damage_at}.img"));
        std::fs::write(&repaired, &only_repaired).unwrap();
        cryptsetup(&["luksDump", repaired.to_str().unwrap()]);
        cryptsetup(&[
            "luksDump",
            "--dump-volume-key",
            "--batch-mode",
            "--key-file",
            dir.path().join("pass").to_str().unwrap(),
            repaired.to_str().unwrap(),
        ]);
        let again = detect(&MemoryDevice::new(bytes)).unwrap().unwrap();
        assert!(again.info().copies.iter().all(|c| c.ok));
        assert!(again.repair_writes().is_none());
    }
}

/// Una copia de seguridad de `cryptsetup luksHeaderBackup` se reconoce y sirve para
/// recuperar un volumen cuyas dos copias se han perdido.
#[test]
fn header_backup_restores_a_wiped_header() {
    if !has_cryptsetup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    for (name, luks1) in [("backup2", false), ("backup1", true)] {
        let img = make(dir.path(), name, &["--sector-size", "512"], luks1);
        let backup = dir.path().join(format!("{name}.hdr"));
        cryptsetup(&[
            "luksHeaderBackup",
            "--batch-mode",
            img.to_str().unwrap(),
            "--header-backup-file",
            backup.to_str().unwrap(),
        ]);
        let backup_bytes = std::fs::read(&backup).unwrap();
        let hdr = luks::inspect_backup(&backup_bytes).unwrap();
        let mut bytes = std::fs::read(&img).unwrap();
        bytes[..64 << 10].fill(0);
        assert!(detect(&MemoryDevice::new(bytes.clone())).unwrap().is_none(), "{name}: sin cabecera no hay LUKS");
        let n = (hdr.segment.offset as usize).min(backup_bytes.len());
        bytes[..n].copy_from_slice(&backup_bytes[..n]);
        let dev = MemoryDevice::new(bytes);
        let layer = detect(&dev).unwrap().unwrap();
        let unlocked = layer.unlock(&dev, &Secret::new(PASS)).unwrap();
        assert!(unlocked.device(&dev).read_vec(0, PLAIN_LEN).unwrap() == plaintext(), "{name}");
    }
    assert!(luks::inspect_backup(&[0u8; 8192]).is_err());
}
