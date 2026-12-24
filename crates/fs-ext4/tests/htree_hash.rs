//! Las funciones hash de los índices htree dan lo mismo que `debugfs dx_hash` para todas
//! las variantes, con y sin semilla, y con nombres cortos, largos y con bytes ≥ 0x80.
#![cfg(unix)]

mod common;

use std::process::Command;

use blocksmith_fs_ext4::htree::dir_hash;

#[test]
fn hashes_match_debugfs() {
    if !common::has("debugfs") || !common::has("mkfs.ext4") {
        eprintln!("sin e2fsprogs: se omite");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("h.img");
    std::fs::File::create(&img).unwrap().set_len(4 << 20).unwrap();
    assert!(Command::new("mkfs.ext4").args(["-q", "-F"]).arg(&img).status().unwrap().success());
    let names: Vec<String> = vec![
        "a".into(),
        "hola.txt".into(),
        "ñandú".into(),
        "Zürich-Ελληνικά-日本語".into(),
        "x".repeat(16),
        "y".repeat(17),
        "z".repeat(32),
        "w".repeat(33),
        "archivo_con_un_nombre_bastante_largo_para_pasar_de_64_bytes_seguro.txt".into(),
        "é".repeat(100),
        "lost+found".into(),
    ];
    let seeds: [(&str, [u32; 4]); 2] = [
        ("00000000-0000-0000-0000-000000000000", [0; 4]),
        // El UUID se guarda tal cual: cada palabra es little endian sobre sus 16 bytes.
        ("01234567-89ab-cdef-0123-456789abcdef", [0x6745_2301, 0xefcd_ab89, 0x6745_2301, 0xefcd_ab89]),
    ];
    let mut checked = 0;
    let mut script = String::new();
    let mut expected = Vec::new();
    for (s_txt, seed) in seeds {
        for v in 0..=5u8 {
            for n in &names {
                script.push_str(&format!("dx_hash -h {v} -s {s_txt} {n}\n"));
                expected.push((v, s_txt, n.clone(), dir_hash(n.as_bytes(), v, seed).unwrap()));
            }
        }
    }
    let sp = dir.path().join("hash.debugfs");
    std::fs::write(&sp, script).unwrap();
    let out = Command::new("debugfs").args(["-f", sp.to_str().unwrap()]).arg(&img).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let got: Vec<(u32, u32)> = text
        .lines()
        .filter_map(|l| {
            let rest = l.split(" is 0x").nth(1)?;
            let (h, m) = rest.split_once(" (minor 0x")?;
            Some((u32::from_str_radix(h, 16).ok()?, u32::from_str_radix(m.trim_end_matches(')'), 16).ok()?))
        })
        .collect();
    assert_eq!(got.len(), expected.len(), "{text}");
    for ((v, s, n, ours), theirs) in expected.iter().zip(&got) {
        assert_eq!(ours, theirs, "versión {v}, semilla {s}, nombre {n:?}");
        checked += 1;
    }
    eprintln!("{checked} hashes coinciden con debugfs");
}
