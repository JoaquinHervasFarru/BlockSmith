#!/bin/bash
# Pruebas de NTFS que necesitan montar volúmenes con ntfs-3g (FUSE), es decir, root.
# Los binarios de prueba se compilan como el usuario normal y solo se ejecutan con sudo.
#
#   scripts/ci-ntfs-root.sh
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
command -v ntfs-3g >/dev/null || { echo "falta ntfs-3g" >&2; exit 1; }
mapfile -t bins < <(cargo test --locked --no-run -p blocksmith-fs-ntfs -p blocksmith-app --message-format=json 2>/dev/null |
  python3 -c '
import json, sys
for line in sys.stdin:
    j = json.loads(line)
    if j.get("reason") == "compiler-artifact" and j.get("executable") and j["profile"]["test"]:
        print(j["target"]["name"] + " " + j["executable"])
')
for entry in "${bins[@]}"; do
  name=${entry%% *}
  bin=${entry#* }
  case "$name" in
    # La app: solo sus pruebas de NTFS (las demás ya se ejecutaron sin root).
    blocksmith_app_lib) sudo -E env "PATH=$PATH" "$bin" ntfs ;;
    blocksmith_fs_ntfs|read|check|rebuild|recover) sudo -E env "PATH=$PATH" "$bin" ;;
    *) ;;
  esac
done
echo "Pruebas de NTFS con ntfs-3g: correctas"
