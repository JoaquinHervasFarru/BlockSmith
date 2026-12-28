# BlockSmith

Verificación, recuperación y reconstrucción de directorios de disco para HFS+, APFS, NTFS y ext4,
con capa de cifrado, monitorización S.M.A.R.T. y medio de arranque externo.

Plan técnico aprobado: [`docs/BlockSmith-Plan-Tecnico-v3.pdf`](docs/BlockSmith-Plan-Tecnico-v3.pdf).
Estado actual: **F7 (NTFS) completada** — además de analizar, reparar en una imagen nueva (F1–F3), vigilar
la salud de los discos (F4), reparar en el propio origen con copia de deshacer (F5) y trabajar con
**volúmenes cifrados** (LUKS1/LUKS2 y BitLocker, F6b), BlockSmith verifica y reconstruye **ext2, ext3 y
ext4** y, en F7, **NTFS** (verificación, reparación de índices y recuperación de archivos), con las
mismas vistas, la misma CLI y la misma escritura directa que HFS+.

[![CI](https://github.com/JoaquinHervasFarru/BlockSmith/actions/workflows/ci.yml/badge.svg)](https://github.com/JoaquinHervasFarru/BlockSmith/actions/workflows/ci.yml)
[![HFS+ en macOS](https://github.com/JoaquinHervasFarru/BlockSmith/actions/workflows/macos-hfs.yml/badge.svg)](https://github.com/JoaquinHervasFarru/BlockSmith/actions/workflows/macos-hfs.yml)
[![Licencia: PolyForm Noncommercial 1.0.0](https://img.shields.io/badge/licencia-PolyForm%20Noncommercial%201.0.0-blue)](LICENSE)

## Requisitos

- Rust ≥ 1.90 y Node.js ≥ 20
- Linux: `libwebkit2gtk-4.1-dev libgtk-3-dev librsvg2-dev libayatana-appindicator3-dev libssl-dev`
- macOS: Xcode Command Line Tools · Windows: WebView2 + MSVC Build Tools

## Puesta en marcha

Instalar las dependencias del frontend:

```bash
cd app && npm install
```

Abrir la UI en el navegador en **modo demostración** (motor simulado, sin Tauri; http://localhost:1420):

```bash
cd app && npm run dev
```

Abrir la app de escritorio con el motor real (Tauri):

```bash
cd app && npm run tauri dev
```

Compilar y probar el motor:

```bash
cargo build --workspace && cargo test --workspace
```

Identificar una imagen desde la CLI:

```bash
cargo run -p blocksmith-cli -- probe ruta/a/imagen.dmg
```

Escanear un volumen HFS+/HFSX o ext2/3/4 (solo lectura; `--json` para salida estructurada, `--tree` para ver el árbol):

```bash
cargo run -p blocksmith-cli -- scan ruta/a/imagen.img
```

Reconstruir el directorio en una imagen nueva (el origen nunca se modifica; `--dry-run` muestra
los cambios sin escribir):

```bash
cargo run -p blocksmith-cli -- rebuild ruta/a/imagen.img --out ruta/a/reparada.img
```

Generar las fixtures de prueba (volumen sano, variante HFSX y una imagen por cada tipo de daño):

```bash
cargo run -p blocksmith-corruptor -- gen --out fixtures/hfsplus
```

Los tests de `fs-hfsplus` validan las fixtures con `fsck.hfsplus` si está instalado
(paquete `hfsprogs` en Debian/Ubuntu), como verificador independiente.

## ext2, ext3 y ext4

El análisis sigue las cinco fases clásicas de verificación de ext: (1) inodos, extents o bloques indirectos
y bloques compartidos; (2) entradas de directorio, `.`/`..`, tipos y sumas de control; (3) conectividad del
árbol; (4) contadores de enlaces; (5) mapas de bits y contadores de grupos y del superbloque. Comprueba las
sumas de control de `metadata_csum` (superbloque, descriptores, inodos, extents, directorios, htree y mapas
de bits) y los índices htree: su estructura y que cada nombre esté en la hoja que le corresponde por su
hash (legacy, half-MD4 y TEA, con y sin signo).

La reconstrucción repara en su sitio: quita entradas inválidas, rehace `.` y `..`, lleva a `lost+found`
(como `#inodo`) las carpetas y archivos desconectados, da una copia propia a los bloques compartidos,
rehace los índices htree dañados (con uno o dos niveles, como el original) calculando el hash de cada
nombre, corrige enlaces, `i_blocks`, la cadena de huérfanos, los mapas de bits y todos los contadores, con
sus sumas de control. Solo si un índice no se puede rehacer (carpetas cifradas o que no distinguen
mayúsculas, o volúmenes sin `dir_index`) la carpeta pasa a ser lineal, que también es válido.

- **Journal pendiente** (el volumen no se desmontó limpiamente): BlockSmith aplica las transacciones
  confirmadas sobre una copia en memoria, nunca sobre el origen, y analiza ese resultado; la reconstrucción
  escribe esas transacciones junto con sus reparaciones, y aparecen en la lista de cambios como «Journal
  aplicado». Respeta las revocaciones y las sumas v1, v2 y v3; descarta la transacción final sin confirmar
  y no aplica los bloques con la suma incorrecta, como el kernel. El journal externo y `fast_commit` aún no
  se reproducen: en ese caso hay que montar el volumen una vez en Linux.
- Funciones como `bigalloc` o `ea_inode` se analizan, pero limitan la reconstrucción y se avisa.
- La escritura directa usa la misma copia de deshacer que HFS+ y, si el volumen tiene journal, escribe la
  reparación como lo hace ext4: los metadatos se copian primero a una **transacción del journal** que se
  confirma con una sola escritura, y solo después se escriben en su sitio. Un corte antes de confirmar deja
  la versión anterior; después, montar el volumen (o analizarlo con BlockSmith, o `e2fsck`) aplica la
  transacción entera. Sin journal (ext2) se escribe directamente, en un orden que evita estados
  incoherentes. En todos los casos, «Transacciones» permite además **revertir** o **completar**.
- Probado cortando en cada escritura posible (corte limpio y a mitad de sector) en ext2, ext3, ext4 y un
  ext4 con el journal pendiente: tras la recuperación normal, el único estado peor que el de partida es
  partir en dos la última escritura del superbloque en discos con sectores de 512 bytes (con
  `metadata_csum`), que deja su suma desfasada y `e2fsck` corrige recalculándola. Si la reparación cortada
  justo después de confirmar se le da a `e2fsck`, el resultado es idéntico, bloque a bloque, al de la
  reparación completa.

Validación: `mkfs.ext4 -d` crea los volúmenes de prueba (ext2, ext3, ext4 con y sin `metadata_csum`,
bloques de 1 KB, `inline_data`, sin extents), `debugfs` les aplica cada tipo de daño y `e2fsck -fn`, como
programa externo, debe detectarlo y dar el resultado reparado por sano. Para el journal, `debugfs` escribe
transacciones reales y el resultado de BlockSmith debe coincidir bloque a bloque con el de
`e2fsck -E journal_only`. `scripts/ext4_pending_journal.py <imagen>` deja pendiente en el journal la
creación de un archivo, para probarlo a mano.

## NTFS

El análisis sigue las etapas de un chkdsk: (0) sector de arranque y su copia, `$MFTMirr`, volumen marcado
como sucio y `$LogFile` con operaciones pendientes; (1) registros de la MFT (firma, protección contra
escrituras partidas, atributos, tramos fuera del volumen, clústeres compartidos, tamaños, `$FILE_NAME`);
(2) índices de carpeta `$I30` (estructura, orden de los nombres con `$UpCase`, entradas a registros
borrados o reutilizados); (3) conectividad (nombres que no están en el índice de su carpeta, carpetas
padre que no existen, enlaces); (4) `$Bitmap` y el mapa de bits de la MFT. Lee archivos residentes,
fragmentados (también con `$ATTRIBUTE_LIST`), dispersos, comprimidos (LZNT1) y flujos alternativos.

La reparación reconstruye los índices de carpeta desde los `$FILE_NAME` de los archivos (árbol B completo),
lleva a una carpeta nueva `found.000` los archivos cuya carpeta no existe, da una copia propia a los
bloques compartidos y corrige enlaces, mapas de bits, `$MFTMirr`, la copia del sector de arranque y la
marca de volumen sucio. Se exporta a una imagen nueva o se aplica en el origen con copia de deshacer; NTFS
se repara en su sitio, así que un corte se resuelve revirtiendo o completando desde «Transacciones».

- `$LogFile`: su formato no es público y sus operaciones no se aplican. Windows 8 y posteriores lo dejan sin
  marca de cierre limpio incluso al desmontar bien, así que solo se avisa; al reparar se reinicia (como
  hacen `chkdsk` y ntfs-3g), para que Windows no reaplique nada viejo encima de lo reparado. Si el volumen
  viene de un apagado brusco, lo más prudente es montarlo antes una vez en Windows.
- **Recuperar archivos** sin tocar el volumen (también los que el índice perdió y los huérfanos):
  `blocksmith-cli recover <imagen> --to <carpeta en otro disco>`. En la app llegará con la vista de
  recuperación.

Validación: `mkntfs` y `ntfs-3g` (como programas externos) crean volúmenes con clústeres de 512 B, 4 KB y
64 KB; cada daño se repara y ntfs-3g debe montar el resultado y leer todos los archivos sin perder
contenido. En la CI de Windows, el propio Windows formatea el volumen (con nombres cortos 8.3), BlockSmith
no debe encontrar nada en él y, tras reparar cada daño, `chkdsk` debe darlo por sano (antes de reparar,
`chkdsk` detecta 9 de los 14 daños; los otros 5 no los mira su análisis en línea).

## Reparar en el propio origen

Desde la comparación de una reconstrucción, «Reparar en el origen…» abre un asistente con comprobaciones
previas (no montado, no es el disco de arranque, journal limpio, salud del disco, copia de deshacer en
otro disco y espacio suficiente) y una confirmación escribiendo el nombre del volumen.

- Antes de escribir se guarda una **copia de deshacer** con los bytes originales y nuevos de cada bloque.
- En HFS+, las estructuras nuevas van a espacio libre y la cabecera del volumen se actualiza al final: un corte
  antes deja la versión anterior intacta (probado cortando en cada escritura posible).
- Al reabrir la app, una transacción interrumpida aparece en «Transacciones» para **revertirla** o
  **completarla**. También se puede deshacer una reparación terminada si el volumen no ha cambiado.

Si el usuario puede escribir en el destino (una imagen suya), todo ocurre dentro de la app. Si no, se usa
`blocksmith-helper` con permisos de administrador:

| Plataforma | Elevación | Instalación |
|---|---|---|
| Linux | `pkexec` (polkit) | Copiar `blocksmith-helper` a `/usr/local/bin` y `docs/packaging/dev.blocksmith.helper.policy` a `/usr/share/polkit-1/actions/` |
| macOS | Diálogo de administrador (`osascript`) | `blocksmith-helper` junto a la app |
| Windows | Pendiente | La escritura directa en discos aún no está disponible |

El helper repite todas las comprobaciones por su cuenta, solo acepta un trabajo cuyo hash coincide con el
que aprobó la app y verifica el volumen al terminar.

## Volúmenes cifrados

| Esquema | Qué hace BlockSmith |
|---|---|
| **LUKS1 / LUKS2** | Desbloqueo con contraseña o archivo de clave (PBKDF2, Argon2i/id; AES-XTS y AES-CBC-ESSIV; sectores de 512 a 4096 bytes). Estado de las dos copias de la cabecera de LUKS2, reparación de una a partir de la otra y restauración desde una copia de `luksHeaderBackup` |
| **BitLocker / To Go** | Desbloqueo con clave de recuperación de 48 dígitos, contraseña, archivo .BEK o sin secreto si el cifrado está suspendido (AES-XTS y AES-CBC). Estado y reparación de las tres copias de los metadatos. El difusor de Windows 7 se detecta pero no se descifra |
| **Core Storage** | Se detecta (FileVault 2 de macOS 10.7–10.12); el desbloqueo aún no está disponible |
| **fscrypt** | Se detecta; los metadatos de ext4 están en claro y no hace falta la clave para verificarlo |

- La clave solo se guarda en memoria mientras la app está abierta; nunca en la base de datos ni en el historial.
- El análisis y la reconstrucción trabajan sobre la vista descifrada. La exportación sale **cifrada por defecto**
  (misma cabecera y misma contraseña); en claro, solo si se pide expresamente.
- La reparación en el origen cifra los sectores antes de pasarlos al helper, que nunca ve la clave.
- Desde la CLI: `blocksmith-cli scan|rebuild <imagen> --key-file <archivo>` (`-` lee la clave de la entrada
  estándar) y `--plain-output` para exportar en claro.

Validación: `cryptsetup` (como programa externo) cifra los volúmenes LUKS de prueba y lee los BitLocker que
genera BlockSmith, obteniendo la misma clave con cada protector; en la CI, el kernel abre ambos con
device-mapper y el contenido debe coincidir byte a byte con el que descifra BlockSmith.

## Salud de los discos

La app lee la salud al abrirse (si la última lectura es antigua) y con «Leer ahora». Para vigilarla de
forma continua, instala el agente como servicio del sistema: las lecturas necesitan permisos de
administrador. El agente escribe en la misma base de datos que la app.

Ver qué haría el agente una vez:

```bash
sudo blocksmith-agent once
```

Generar la definición del servicio (systemd en Linux, launchd en macOS, `sc.exe` en Windows):

```bash
blocksmith-agent print-service
```

| Plataforma | Lectura |
|---|---|
| Linux | Nativa (`SG_IO` para SATA, ioctl NVMe); si un disco no la admite, `smartctl` si está instalado |
| macOS | `smartctl` (smartmontools) como programa externo |
| Windows | `smartctl` por ahora; la lectura nativa está pendiente |

Para demostraciones y pruebas sin hardware, `BLOCKSMITH_HEALTH_REPLAY=app/e2e/replay-demo.json` sustituye
los discos reales por lecturas definidas en ese archivo.

## Estructura

| Ruta | Contenido |
|---|---|
| `crates/` | Motor en Rust: io, partition, crypto-layers, smart, fs-core, fs-hfsplus, fs-apfs, fs-ntfs, fs-ext4, engine (reparto por formato), analyzer, rebuilder, txwriter, cli |
| `helper/` | Proceso privilegiado para la escritura directa |
| `agent/` | Agente de salud de discos (servicio del sistema) |
| `crates/store`, `crates/health` | Base de datos compartida y lógica de salud (reglas, recolector) |
| `app/src-tauri/` | App de escritorio: comandos IPC, trabajos, SQLite (`migrations/`) |
| `app/ui/` | React + TS: `styles/` (tokens), `mocks/`, `api/`, `components/`, `views/` |
| `live/` | Receta del USB de arranque |
| `fixtures/`, `tools/corruptor/` | Imágenes de prueba y generador de daños |
| `docs/` | Plan, sistema de diseño y registro clean-room |

## Datos simulados

`app/ui/src/mocks/data.ts` cubre 5 discos, 6 orígenes, 7 volúmenes (todos los formatos),
5 capas de cifrado, sesiones, hallazgos, reconstrucciones, diff, una transacción interrumpida,
30 días de S.M.A.R.T., alertas, informes y medios de arranque. La UI los usa automáticamente
fuera de Tauri. Dentro de Tauri se fuerzan con `VITE_USE_MOCKS=true`.

## Integración continua

Cada *push* a `main` y cada *pull request* ejecutan, en GitHub Actions:

| Workflow | Qué comprueba |
|---|---|
| `ci.yml` · Linux | `cargo fmt`, `clippy -D warnings` y todos los tests, incluidos los que validan las reconstrucciones con `fsck.hfsplus` |
| `ci.yml` · MSRV | Compilación con Rust 1.90 |
| `ci.yml` · Windows y macOS | `clippy -D warnings` y todos los tests |
| `ci.yml` · Interfaz | Tipos de TypeScript y compilación de la UI |
| `ci.yml` · Extremo a extremo | `scripts/ci-e2e-linux.sh`: recorrido en el navegador (motor simulado) y las tres pruebas de la app real con tauri-driver; las capturas quedan como artefacto |
| `ci.yml` · Licencias | `scripts/licenses.py --check` |
| `macos-hfs.yml` | `scripts/macos-hfs-validate.sh` en macOS: volúmenes creados por `hdiutil` (HFS+, HFS+ con registro y HFSX; GPT, APM, MBR y sin mapa) con miles de archivos, Unicode, enlaces duros, xattrs, *resource forks* y compresión HFS. Escaneo sin hallazgos, reconstrucción validada con el `fsck_hfs` de Apple y comparación del volumen montado (contenido, xattrs, flags, CNID y fechas); lectura de UDRO/UDZO/UDBZ/UDTO, error claro con ULFO/ULMO, y reparación de daños sobre un volumen de Apple. También se ejecuta cada semana |

## Licencia

BlockSmith se publica bajo la [PolyForm Noncommercial License 1.0.0](LICENSE).

- **Uso no comercial libre**: uso personal, estudio, investigación, organizaciones sin ánimo de
  lucro, centros educativos y organismos públicos pueden usarlo, modificarlo y compartirlo.
  Las copias deben incluir la licencia y la línea `Required Notice:` de [`NOTICE`](NOTICE).
- **Uso comercial** (venderlo, incluirlo en un producto o servicio de pago, usarlo para dar
  servicio a clientes…): requiere una licencia comercial aparte, con reconocimiento de autoría y
  remuneración acordados. Ver [`COMMERCIAL.md`](COMMERCIAL.md).
- Contribuciones: ver [`CONTRIBUTING.md`](CONTRIBUTING.md).
- Componentes de terceros: [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md), generado y
  comprobado en la CI con `python3 scripts/licenses.py --check`.
