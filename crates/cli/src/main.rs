//! blocksmith-cli: herramienta de desarrollo y diagnóstico del motor.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Context};
use blocksmith_crypto_layers::{detect as detect_encryption, CryptoError, Layer, Secret, UnlockedLayer};
use blocksmith_engine::AnyVolume;
use blocksmith_fs_core::{Progress, Severity, TreeEntry};
use blocksmith_io::{open_image, BlockDevice, Slice};
use blocksmith_partition::{detect, Hint, Scheme};
use blocksmith_rebuilder::summary::change_label;
use blocksmith_rebuilder::{encrypt_plan, export_image, summarize};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "blocksmith-cli", version, about = "Motor de BlockSmith desde la terminal (solo lectura)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Identifica formato de imagen, particiones y sistemas de archivos.
    Probe { path: PathBuf },
    /// Escanea un volumen (HFS+/HFSX, ext2/3/4, NTFS) y lista los hallazgos.
    Scan {
        path: PathBuf,
        /// Índice de partición (por defecto, el primer volumen reconocible).
        #[arg(long)]
        partition: Option<u32>,
        /// Salida en JSON.
        #[arg(long)]
        json: bool,
        /// Muestra también el árbol de carpetas tal como lo ve el análisis.
        #[arg(long)]
        tree: bool,
        /// Archivo con la contraseña o la clave de un volumen cifrado («-» = entrada estándar).
        #[arg(long)]
        key_file: Option<PathBuf>,
    },
    /// Copia los archivos del volumen a una carpeta, sin modificarlo (NTFS).
    Recover {
        path: PathBuf,
        /// Carpeta de destino (en otro disco).
        #[arg(long)]
        to: PathBuf,
        #[arg(long)]
        partition: Option<u32>,
        #[arg(long)]
        key_file: Option<PathBuf>,
    },
    /// Reconstruye el directorio y lo exporta a una imagen NUEVA (el origen no se modifica).
    Rebuild {
        path: PathBuf,
        /// Archivo de salida; no debe existir.
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long)]
        partition: Option<u32>,
        /// Solo muestra los cambios previstos, sin escribir nada.
        #[arg(long)]
        dry_run: bool,
        /// Muestra todos los cambios (por defecto, los 40 primeros).
        #[arg(long)]
        all: bool,
        /// Archivo con la contraseña o la clave de un volumen cifrado («-» = entrada estándar).
        #[arg(long)]
        key_file: Option<PathBuf>,
        /// Exporta el volumen descifrado, sin cifrado. Por defecto, un volumen cifrado se
        /// exporta cifrado con su misma cabecera.
        #[arg(long)]
        plain_output: bool,
    },
}

/// Volumen elegido: rango dentro del dispositivo y, si está cifrado, su capa desbloqueada.
struct Target {
    start: u64,
    len: u64,
    label: String,
    layer: Option<(Layer, UnlockedLayer)>,
}

/// Lee el secreto de un archivo, o de la entrada estándar con «-» (sin el salto de línea final).
fn read_secret(path: &Path) -> anyhow::Result<Secret> {
    if path == Path::new("-") {
        let mut buf = Vec::new();
        std::io::stdin().read_to_end(&mut buf)?;
        if buf.last() == Some(&b'\n') {
            buf.pop();
        }
        return Ok(Secret::new(buf));
    }
    Ok(Secret::new(std::fs::read(path).with_context(|| format!("no se pudo leer {}", path.display()))?))
}

fn unlock(layer: &Layer, dev: &dyn BlockDevice, secret: &Secret, label: &str) -> anyhow::Result<UnlockedLayer> {
    layer.unlock(dev, secret).map_err(|e| match e {
        CryptoError::WrongSecret => anyhow::anyhow!("{label}: la contraseña o la clave no es correcta"),
        other => anyhow::anyhow!("{label}: {other}"),
    })
}

/// Busca el primer volumen reconocible (o el de la partición pedida), descifrándolo si
/// está cifrado y se ha dado la clave.
fn choose_volume(dev: &dyn BlockDevice, partition: Option<u32>, secret: Option<&Secret>) -> anyhow::Result<Target> {
    let (_, vols, _) = candidate_volumes(dev)?;
    for (idx, start, len, label) in vols {
        if partition.is_some_and(|p| p != idx) {
            continue;
        }
        let slice = Slice::new(dev, start, len)?;
        if AnyVolume::open(&slice)?.is_some() {
            return Ok(Target { start, len, label, layer: None });
        }
        if let Some(layer) = detect_encryption(&slice)? {
            let scheme = scheme_name(&layer);
            let Some(secret) = secret else {
                bail!("{label} está cifrado con {scheme}: indica la contraseña o la clave con --key-file")
            };
            let unlocked = unlock(&layer, &slice, secret, &label)?;
            if AnyVolume::open(&unlocked.device(&slice))?.is_none() {
                bail!("{label} se ha descifrado, pero no contiene un sistema de archivos soportado");
            }
            return Ok(Target { start, len, label: format!("{label} ({scheme})"), layer: Some((layer, unlocked)) });
        }
    }
    bail!("no se encontró ningún volumen HFS+/HFSX, ext2/3/4 ni NTFS")
}

fn scheme_name(layer: &Layer) -> String {
    serde_json::to_value(layer.info().scheme).ok().and_then(|v| v.as_str().map(str::to_uppercase)).unwrap_or_default()
}

/// Vista legible del volumen: la propia partición o su versión descifrada.
fn plain_view<'a>(slice: &'a Slice<'a>, t: &Target) -> Box<dyn BlockDevice + 'a> {
    match &t.layer {
        Some((_, u)) => Box::new(u.device(slice)),
        None => Box::new(slice),
    }
}

struct CliProgress {
    quiet: bool,
}

impl Progress for CliProgress {
    fn phase(&mut self, name: &str) {
        if !self.quiet {
            eprintln!("  · {name}");
        }
    }
    fn advance(&mut self, _done: u64, _total: u64) {}
    fn is_cancelled(&self) -> bool {
        false
    }
}

/// (índice de partición, offset, longitud, etiqueta)
type Candidate = (u32, u64, u64, String);

/// Rangos donde buscar volúmenes.
fn candidate_volumes(dev: &dyn BlockDevice) -> anyhow::Result<(Scheme, Vec<Candidate>, Vec<String>)> {
    let table = detect(dev)?;
    let mut out = Vec::new();
    if table.scheme == Scheme::None {
        out.push((0, 0, dev.len(), "dispositivo completo".to_string()));
    }
    for p in &table.partitions {
        if matches!(p.hint, Hint::Free | Hint::Reserved) {
            continue;
        }
        out.push((p.index, p.start, p.len, format!("{} «{}» ({})", p.index, p.name, p.type_id)));
    }
    Ok((table.scheme, out, table.warnings))
}

fn human(bytes: u64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1000.0 && i < units.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    format!("{v:.1} {}", units[i])
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).init();
    match Cli::parse().cmd {
        Cmd::Probe { path } => {
            let dev = open_image(&path).with_context(|| format!("no se pudo abrir {}", path.display()))?;
            let udif = blocksmith_io::udif::has_koly_trailer(&blocksmith_io::RawImage::open(&path)?)?;
            println!("{}", path.display());
            println!("  formato:     {}", if udif { "UDIF (.dmg)" } else { "raw" });
            println!("  tamaño:      {} ({} bytes)", human(dev.len()), dev.len());
            let (scheme, vols, warnings) = candidate_volumes(dev.as_ref())?;
            println!("  particiones: {scheme:?}");
            for w in warnings {
                println!("  aviso:       {w}");
            }
            for (_, start, len, label) in vols {
                let slice = Slice::new(dev.as_ref(), start, len)?;
                if let Some(layer) = detect_encryption(&slice)? {
                    let i = layer.info();
                    println!("    - {label}: {} → cifrado {} · {}", human(len), scheme_name(&layer), i.cipher);
                    println!("        {} keyslots · datos desde el byte {}", i.keyslots, i.data_offset);
                    for c in &i.copies {
                        println!(
                            "        {} {} (offset {}){}",
                            if c.ok { "✓" } else { "✗" },
                            c.label,
                            c.offset,
                            c.detail.as_deref().map(|d| format!(": {d}")).unwrap_or_default()
                        );
                    }
                    continue;
                }
                let fs = match AnyVolume::open(&slice) {
                    Ok(Some(v)) => {
                        let s = v.summary();
                        let kind = match &v {
                            AnyVolume::Hfs(h) => format!(
                                "{}{}",
                                if s.fs_type == "hfsx" { "HFSX" } else { "HFS+" },
                                if h.wrapped { " (en wrapper HFS)" } else { "" }
                            ),
                            AnyVolume::Ext4(e) => ext_flavour(&e.sb).into(),
                            AnyVolume::Ntfs(n) => format!("NTFS {}.{}", n.version.0, n.version.1),
                        };
                        format!(
                            "{kind}{} · bloques de {} B · {} bloques · {}",
                            s.name.map(|n| format!(" «{n}»")).unwrap_or_default(),
                            s.block_size,
                            s.total_blocks,
                            if s.journaled { "con journal" } else { "sin journal" }
                        )
                    }
                    Ok(None) => "sistema de archivos no reconocido en esta fase".into(),
                    Err(e) => format!("no se puede tratar: {e}"),
                };
                println!("    - {label}: {} → {fs}", human(len));
            }
        }
        Cmd::Scan { path, partition, json, tree, key_file } => {
            let dev = open_image(&path).with_context(|| format!("no se pudo abrir {}", path.display()))?;
            let secret = key_file.as_deref().map(read_secret).transpose()?;
            let t = choose_volume(dev.as_ref(), partition, secret.as_ref())?;
            let label = t.label.clone();
            let slice = Slice::new(dev.as_ref(), t.start, t.len)?;
            let plain = plain_view(&slice, &t);
            if !json {
                eprintln!("Escaneando {label} (solo lectura)…");
            }
            let t0 = Instant::now();
            let a = blocksmith_engine::analyze(plain.as_ref(), &mut CliProgress { quiet: json }, false)?
                .expect("comprobado arriba");
            if json {
                println!("{}", serde_json::to_string_pretty(&a.result)?);
                return Ok(());
            }
            let r = &a.result;
            let s = &r.stats;
            println!();
            println!("Volumen «{}» · {:?}", r.info.name.as_deref().unwrap_or("?"), r.info.kind);
            if a.summary.fs_type == "ntfs" {
                println!(
                    "  {} archivos · {} carpetas · {} registros de la MFT en uso ({} ilegibles) · {:.1} % de archivos fragmentados",
                    s.files, s.folders, s.nodes_total, s.nodes_damaged, s.fragmentation_pct
                );
            } else if a.summary.fs_type != "ext4" {
                println!("  {} archivos · {} carpetas · catálogo de {} nodos ({} dañados) · {:.1} % de espacio sin usar en hojas",
                    s.files, s.folders, s.nodes_total, s.nodes_damaged, s.fragmentation_pct);
            } else {
                println!(
                    "  {} archivos · {} carpetas · {} inodos en uso · {:.1} % de archivos fragmentados",
                    s.files, s.folders, s.nodes_total, s.fragmentation_pct
                );
            }
            let count = |sev| r.findings.iter().filter(|f| f.severity == sev).count();
            println!(
                "  Hallazgos: {} críticos · {} menores · {} cosméticos  ({:.2} s)",
                count(Severity::Critical),
                count(Severity::Minor),
                count(Severity::Cosmetic),
                t0.elapsed().as_secs_f32()
            );
            for f in &r.findings {
                let sev = match f.severity {
                    Severity::Critical => "CRÍTICO ",
                    Severity::Minor => "menor   ",
                    Severity::Cosmetic => "cosmético",
                };
                println!("  [{sev}] {:<24} {}", f.code, f.message);
                if let Some(p) = &f.path {
                    println!("             {:<24} {p}", "");
                }
            }
            if r.findings.is_empty() {
                println!("  ✓ No se encontraron problemas.");
            }
            if tree {
                println!();
                print_tree(&a.entries, a.root_id);
            }
        }
        Cmd::Recover { path, to, partition, key_file } => {
            let dev = open_image(&path).with_context(|| format!("no se pudo abrir {}", path.display()))?;
            let secret = key_file.as_deref().map(read_secret).transpose()?;
            let t = choose_volume(dev.as_ref(), partition, secret.as_ref())?;
            let slice = Slice::new(dev.as_ref(), t.start, t.len)?;
            let plain = plain_view(&slice, &t);
            eprintln!("Recuperando {} en {} (el origen no se modifica)…", t.label, to.display());
            let r = blocksmith_engine::recover(plain.as_ref(), &to, &mut CliProgress { quiet: false })?;
            println!("{} archivos copiados ({})", r.files_copied, human(r.bytes_copied));
            if !r.failed.is_empty() {
                println!("No se pudieron copiar {}:", r.failed.len());
                for f in r.failed.iter().take(50) {
                    println!("  · {f}");
                }
                std::process::exit(1);
            }
        }
        Cmd::Rebuild { path, out, partition, dry_run, all, key_file, plain_output } => {
            if out.is_none() && !dry_run {
                bail!("indica --out <archivo nuevo> o usa --dry-run");
            }
            let dev = open_image(&path).with_context(|| format!("no se pudo abrir {}", path.display()))?;
            let secret = key_file.as_deref().map(read_secret).transpose()?;
            let t = choose_volume(dev.as_ref(), partition, secret.as_ref())?;
            let (start, len, label) = (t.start, t.len, t.label.clone());
            let slice = Slice::new(dev.as_ref(), start, len)?;
            let plain = plain_view(&slice, &t);
            eprintln!("Reconstruyendo {label} (el origen no se modifica)…");
            let mut progress = CliProgress { quiet: false };
            let a = blocksmith_engine::analyze(plain.as_ref(), &mut progress, true)?.expect("comprobado");
            let before = a.result.findings.iter().filter(|f| f.severity != Severity::Cosmetic).count();
            if let Some(j) = &a.journal {
                eprintln!("  · Journal: {} pendiente(s), aplicada(s) sobre una copia en memoria", j.transactions);
            }
            let plan = a.plan.expect("pedido");
            let sum = summarize(&plan);
            println!();
            println!(
                "Directorio: {} nodos → {} nodos{}",
                sum.nodes_before,
                sum.nodes_after,
                if sum.nodes_after < sum.nodes_before {
                    format!(" ({:.0} % más compacto)", 100.0 * (1.0 - sum.nodes_after as f64 / sum.nodes_before as f64))
                } else {
                    String::new()
                }
            );
            println!(
                "Problemas antes: {before} · recuperados: {} · perdidos: {} · escritura: {}",
                sum.recovered,
                sum.lost,
                human(sum.bytes_to_write)
            );
            for (k, v) in &sum.by_change {
                println!("  {k}: {v}");
            }
            let limit = if all { usize::MAX } else { 40 };
            for d in plan.diff.iter().take(limit) {
                let path = d.new_path.as_deref().or(d.old_path.as_deref()).unwrap_or("—");
                println!("  · {:<36} {path}", change_label(d.change));
                if let Some(n) = &d.note {
                    println!("    {:<36} {n}", "");
                }
            }
            if plan.diff.len() > limit {
                println!("  … y {} cambios más (usa --all)", plan.diff.len() - limit);
            }
            if dry_run {
                println!("\nSimulación: no se ha escrito nada.");
                return Ok(());
            }
            let out = out.expect("comprobado arriba");
            let report = match &t.layer {
                // Cifrado (por defecto): copia completa con la misma cabecera y el texto cifrado nuevo.
                Some((_, u)) if !plain_output => {
                    let cplan = encrypt_plan(&plan, u, &slice)?;
                    export_image(dev.as_ref(), start, len, &cplan, &out, &mut progress)?
                }
                // En claro, solo si se pide: el volumen descifrado, sin particiones ni cabecera.
                Some(_) => export_image(plain.as_ref(), 0, plain.len(), &plan, &out, &mut progress)?,
                None => export_image(dev.as_ref(), start, len, &plan, &out, &mut progress)?,
            };
            println!(
                "\nImagen reparada: {} ({} de datos copiados, {} escrituras, {})",
                out.display(),
                human(report.bytes_copied),
                report.writes_applied,
                human(report.bytes_written)
            );

            // Verificación independiente de la imagen nueva (descifrándola si está cifrada).
            let fixed = open_image(&out)?;
            let (fstart, flen) = if t.layer.is_some() && plain_output { (0, fixed.len()) } else { (start, len) };
            let fslice = Slice::new(fixed.as_ref(), fstart, flen)?;
            let fplain: Box<dyn BlockDevice + '_> = match (&t.layer, &secret) {
                (Some(_), Some(secret)) if !plain_output => {
                    let layer =
                        detect_encryption(&fslice)?.context("la imagen nueva ya no tiene la cabecera de cifrado")?;
                    Box::new(unlock(&layer, &fslice, secret, "imagen nueva")?.device(&fslice))
                }
                _ => Box::new(&fslice),
            };
            let verify = blocksmith_engine::analyze(fplain.as_ref(), &mut CliProgress { quiet: true }, false)?
                .context("la imagen nueva no contiene el volumen")?;
            let vr = &verify.result;
            let remaining: Vec<_> = vr.findings.iter().filter(|f| f.severity != Severity::Cosmetic).collect();
            if remaining.is_empty() {
                println!(
                    "Verificación: ✓ la imagen reparada no tiene problemas ({} archivos, {} carpetas).",
                    vr.stats.files, vr.stats.folders
                );
            } else {
                println!("Verificación: ✗ quedan {} problemas:", remaining.len());
                for f in remaining {
                    println!("  [{:?}] {} {}", f.severity, f.code, f.message);
                }
                std::process::exit(1);
            }
        }
    }
    Ok(())
}

/// ext2, ext3 o ext4 según las funciones activas.
fn ext_flavour(sb: &blocksmith_fs_ext4::superblock::Superblock) -> &'static str {
    use blocksmith_fs_ext4::superblock::{compat, incompat, ro_compat};
    let ext4 = incompat::EXTENTS | incompat::BIT64 | incompat::FLEX_BG | incompat::INLINE_DATA;
    if sb.feature_incompat & ext4 != 0 || sb.has_ro_compat(ro_compat::METADATA_CSUM | ro_compat::HUGE_FILE) {
        "ext4"
    } else if sb.has_compat(compat::HAS_JOURNAL) {
        "ext3"
    } else {
        "ext2"
    }
}

fn print_tree(entries: &[TreeEntry], root: u64) {
    let mut children: std::collections::HashMap<u64, Vec<&TreeEntry>> = std::collections::HashMap::new();
    for e in entries.iter().filter(|e| e.id != root) {
        children.entry(e.parent).or_default().push(e);
    }
    fn walk(children: &std::collections::HashMap<u64, Vec<&TreeEntry>>, id: u64, depth: usize) {
        let mut list = children.get(&id).cloned().unwrap_or_default();
        list.sort_by_key(|e| e.name.to_lowercase());
        for e in list {
            if e.is_folder {
                println!("{}{}/", "  ".repeat(depth), e.name);
                walk(children, e.id, depth + 1);
            } else {
                println!("{}{}  ({})", "  ".repeat(depth), e.name, human(e.size_bytes));
            }
        }
    }
    println!("/");
    walk(&children, root, 1);
}
