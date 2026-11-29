//! Interoperabilidad de BitLocker con cryptsetup (que lee BitLocker y se ha validado
//! con volúmenes creados por Windows): los volúmenes que genera BlockSmith para sus
//! pruebas los interpreta cryptsetup, y con cada protector obtiene la misma clave de
//! cifrado del volumen (FVEK). Si cryptsetup no está instalado, se omite.
//!
//! El camino de los datos (IV de cada sector, primeros sectores reubicados, zonas de
//! ceros) se comprueba en la CI abriendo los volúmenes con device-mapper:
//! scripts/ci-crypto-dm.sh.

use std::process::Command;

use blocksmith_crypto_layers::bitlocker::{fixtures, method};

const RP: &str = "000011-000022-000033-000044-000055-000066-000077-000088";

fn has_cryptsetup() -> bool {
    Command::new("cryptsetup").arg("--version").output().is_ok_and(|o| o.status.success())
}

/// Clave del volumen que obtiene cryptsetup con un secreto (o el error).
fn volume_key(image: &std::path::Path, key_file: &std::path::Path) -> Result<String, String> {
    let o = Command::new("cryptsetup")
        .args(["--disable-locks", "bitlkDump", "--dump-volume-key", "--batch-mode", "--key-file"])
        .arg(key_file)
        .arg(image)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&o.stdout).to_string();
    if !o.status.success() {
        return Err(String::from_utf8_lossy(&o.stderr).to_string());
    }
    let dump = text.split("MK dump:").nth(1).ok_or_else(|| text.clone())?;
    Ok(dump.chars().filter(|c| c.is_ascii_hexdigit()).collect::<String>().to_lowercase())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[test]
fn cryptsetup_reads_our_bitlocker_volumes_and_derives_the_same_key() {
    if !has_cryptsetup() {
        eprintln!("cryptsetup no está instalado: se omite");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let plain: Vec<u8> = (0..8usize << 20).map(|i| (i * 7 % 253) as u8).collect();
    // Contraseña solo ASCII: cryptsetup calcula la longitud en UTF-16 a partir de los
    // bytes UTF-8 y con caracteres no ASCII incluye bytes de más; Windows (y BlockSmith)
    // derivan la clave del texto en UTF-16LE sin terminador.
    let password = "Contrasena-de-prueba 2026";
    let rp_file = dir.path().join("rp");
    let pw_file = dir.path().join("pw");
    std::fs::write(&rp_file, RP).unwrap();
    std::fs::write(&pw_file, password).unwrap();
    for (name, m) in [
        ("xts128", method::AES128_XTS),
        ("xts256", method::AES256_XTS),
        ("cbc128", method::AES128_CBC),
        ("cbc256", method::AES256_CBC),
    ] {
        let b = fixtures::build(
            &plain,
            &fixtures::Options {
                method: m,
                recovery_password: Some(RP),
                password: Some(password),
                startup_key: true,
                ..Default::default()
            },
        );
        let img = dir.path().join(format!("{name}.img"));
        let bek = dir.path().join(format!("{name}.BEK"));
        std::fs::write(&img, &b.image).unwrap();
        std::fs::write(&bek, b.bek.as_ref().unwrap()).unwrap();

        let dump = Command::new("cryptsetup").args(["--disable-locks", "bitlkDump"]).arg(&img).output().unwrap();
        assert!(dump.status.success(), "{name}: {}", String::from_utf8_lossy(&dump.stderr));
        let text = String::from_utf8_lossy(&dump.stdout);
        for expected in ["recovery passphrase", "with passphrase", "startup key", "FVEK", "Volume header"] {
            assert!(text.contains(expected), "{name}: falta «{expected}» en:\n{text}");
        }

        let fvek = hex(&b.fvek);
        for (what, key) in [("clave de recuperación", &rp_file), ("contraseña", &pw_file), ("archivo .BEK", &bek)] {
            assert_eq!(
                volume_key(&img, key).unwrap_or_else(|e| panic!("{name} con {what}: {e}")),
                fvek,
                "{name} con {what}"
            );
        }
        let wrong = dir.path().join("mala");
        std::fs::write(&wrong, "000011-000022-000033-000044-000055-000066-000077-000099").unwrap();
        assert!(volume_key(&img, &wrong).is_err(), "{name}: acepta una clave de recuperación incorrecta");
    }
}
