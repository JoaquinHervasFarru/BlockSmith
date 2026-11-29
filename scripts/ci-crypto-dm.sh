#!/bin/bash
# Validación del camino de los datos cifrados con el kernel (device-mapper), como
# referencia independiente de BlockSmith. Necesita root (o sudo sin contraseña),
# cryptsetup y device-mapper; si falta algo, se omite con un aviso.
#
#   scripts/ci-crypto-dm.sh [carpeta_de_trabajo]
#
# 1. BitLocker: los volúmenes que genera BlockSmith (los cuatro métodos de cifrado) se
#    abren con `cryptsetup open --type bitlk`; el contenido que da el kernel debe ser
#    idéntico byte a byte al que da BlockSmith al descifrar.
# 2. LUKS2: una imagen HFS+ dañada, cifrada por cryptsetup, se reconstruye con
#    blocksmith-cli (exportación cifrada); el kernel la abre y fsck.hfsplus la acepta.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
W=${1:-$(mktemp -d)}
mkdir -p "$W"
SUDO=""
if [ "$(id -u)" -ne 0 ]; then
  if sudo -n true 2>/dev/null; then SUDO="sudo -n"; else echo "Sin root ni sudo: se omite la validación con device-mapper"; exit 0; fi
fi
if ! command -v cryptsetup >/dev/null; then echo "cryptsetup no está instalado: se omite"; exit 0; fi
$SUDO modprobe dm_crypt 2>/dev/null || true
if ! $SUDO dmsetup version >/dev/null 2>&1; then echo "device-mapper no disponible: se omite"; exit 0; fi

MAPPED=""
cleanup() {
  for m in $MAPPED; do $SUDO cryptsetup close "$m" 2>/dev/null || true; done
}
trap cleanup EXIT

open_dev() { # open_dev <tipo> <imagen> <archivo-clave> <nombre>
  $SUDO cryptsetup open --type "$1" --readonly --key-file "$3" "$2" "$4"
  MAPPED="$MAPPED $4"
}

close_dev() {
  $SUDO cryptsetup close "$1"
  MAPPED=$(echo "$MAPPED" | sed "s/ $1//")
}

echo "== BitLocker: volúmenes de BlockSmith abiertos por el kernel"
cargo run -q --locked -p blocksmith-crypto-layers --example make_bitlocker -- "$W/bitlk" >/dev/null
printf '%s' "000011-000022-000033-000044-000055-000066-000077-000088" >"$W/bitlk/rp"
for v in xts128 xts256 cbc128 cbc256; do
  name="bs-bitlk-$v-$$"
  open_dev bitlk "$W/bitlk/$v.img" "$W/bitlk/rp" "$name"
  size=$(stat -c %s "$W/bitlk/$v.plain")
  if $SUDO cmp -n "$size" "/dev/mapper/$name" "$W/bitlk/$v.plain"; then
    echo "✓ $v: el kernel descifra lo mismo que BlockSmith ($size bytes)"
  else
    echo "✗ $v: el contenido descifrado difiere"
    $SUDO cmp -l -n "$size" "/dev/mapper/$name" "$W/bitlk/$v.plain" | head -5 || true
    exit 1
  fi
  close_dev "$name"
done

echo "== LUKS2: reconstrucción cifrada por BlockSmith abierta por el kernel"
cargo build -q --locked -p blocksmith-cli -p blocksmith-corruptor
cargo run -q --locked -p blocksmith-corruptor -- gen --out "$W/hfs" >/dev/null
cp "$W/hfs/dañado-folder-and-thread-lost.img" "$W/luks.img"
truncate -s +4M "$W/luks.img"
printf '%s' "clave dm" >"$W/luks.pass"
cryptsetup reencrypt --disable-locks --batch-mode --encrypt --type luks2 --reduce-device-size 4M \
  --luks2-metadata-size 16k --luks2-keyslots-size 1m --sector-size 4096 \
  --pbkdf pbkdf2 --pbkdf-force-iterations 1000 --key-file "$W/luks.pass" "$W/luks.img" 2>/dev/null
rm -f "$W/luks-reparada.img"
"$ROOT/target/debug/blocksmith-cli" rebuild "$W/luks.img" --key-file "$W/luks.pass" --out "$W/luks-reparada.img" | tail -n 1
name="bs-luks-$$"
open_dev luks "$W/luks-reparada.img" "$W/luks.pass" "$name"
if $SUDO fsck.hfsplus -fn "/dev/mapper/$name" | tail -n 1 | grep -q "appears to be OK"; then
  echo "✓ LUKS2: fsck.hfsplus acepta la reconstrucción cifrada, descifrada por el kernel"
else
  $SUDO fsck.hfsplus -fn "/dev/mapper/$name" || true
  echo "✗ LUKS2: fsck.hfsplus rechaza la reconstrucción"
  exit 1
fi
close_dev "$name"
echo "Validación con device-mapper superada."
