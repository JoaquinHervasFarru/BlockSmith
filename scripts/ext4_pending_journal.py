#!/usr/bin/env python3
"""Deja pendiente en el journal de un ext4 la creación de un archivo, como si el sistema
se hubiera apagado justo después de confirmar la transacción.

    scripts/ext4_pending_journal.py <imagen> [ruta-en-el-volumen] [archivo-con-el-contenido]

Hace la operación con debugfs en una copia, compara bloque a bloque y escribe los bloques
que cambian (salvo el superbloque) como una transacción del journal del original con
`debugfs jo -c / jw / jc`. Necesita e2fsprogs. Imprime el contenido esperado del archivo."""
import os, shutil, subprocess, sys, tempfile

img = sys.argv[1]
target = sys.argv[2] if len(sys.argv) > 2 else "/nuevo/desde-journal.txt"
bs = int(subprocess.run(["dumpe2fs", "-h", img], capture_output=True, text=True).stdout
         .split("Block size:")[1].split()[0])
with tempfile.TemporaryDirectory() as tmp:
    src = sys.argv[3] if len(sys.argv) > 3 else os.path.join(tmp, "contenido.txt")
    if len(sys.argv) <= 3:
        open(src, "w").write("solo existo en el journal\n" * 300)
    copy = os.path.join(tmp, "copia.img")
    shutil.copyfile(img, copy)
    parent = os.path.dirname(target)
    script = os.path.join(tmp, "mk.debugfs")
    open(script, "w").write((f"mkdir {parent}\n" if parent not in ("", "/") else "") + f"write {src} {target}\n")
    subprocess.run(["debugfs", "-w", "-f", script, copy], check=True, capture_output=True)
    a, b = open(img, "rb").read(), open(copy, "rb").read()
    first = 1 if bs > 1024 else 2  # el superbloque no se registra
    changed = [i for i in range(first, len(a) // bs) if a[i * bs:(i + 1) * bs] != b[i * bs:(i + 1) * bs]]
    blocks = os.path.join(tmp, "bloques.bin")
    open(blocks, "wb").write(b"".join(b[i * bs:(i + 1) * bs] for i in changed))
    jscript = os.path.join(tmp, "jw.debugfs")
    open(jscript, "w").write(f"jo -c\njw -b {','.join(map(str, changed))} {blocks}\njc\n")
    subprocess.run(["debugfs", "-w", "-f", jscript, img], check=True, capture_output=True)
    print(f"{len(changed)} bloques pendientes en el journal: {target}", file=sys.stderr)
