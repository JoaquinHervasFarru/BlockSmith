//! Genera volúmenes BitLocker de prueba (para comprobarlos con otras herramientas).
//! Uso: cargo run --example make_bitlocker -- <carpeta>
use blocksmith_crypto_layers::bitlocker::{fixtures, method};

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn main() {
    let dir = std::path::PathBuf::from(std::env::args().nth(1).expect("carpeta"));
    std::fs::create_dir_all(&dir).unwrap();
    let plain: Vec<u8> = (0..16usize << 20).map(|i| (i * 7 % 253) as u8).collect();
    let rp = "000011-000022-000033-000044-000055-000066-000077-000088";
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
                recovery_password: Some(rp),
                password: Some(if name == "xts256" { "contrasena" } else { "contraseña" }),
                startup_key: true,
                ..Default::default()
            },
        );
        std::fs::write(dir.join(format!("{name}.img")), &b.image).unwrap();
        std::fs::write(dir.join(format!("{name}.plain")), &b.expected_plain).unwrap();
        std::fs::write(dir.join(format!("{name}.fvek")), hex(&b.fvek)).unwrap();
        std::fs::write(dir.join(format!("{name}.BEK")), b.bek.unwrap()).unwrap();
    }
    let b = fixtures::build(&plain, &fixtures::Options { clear_key: true, ..Default::default() });
    std::fs::write(dir.join("clearkey.img"), &b.image).unwrap();
    std::fs::write(dir.join("clearkey.fvek"), hex(&b.fvek)).unwrap();
    println!("listo en {}", dir.display());
}
