# Registro clean-room

BlockSmith es un producto independiente. Comparte una idea funcional con otras utilidades de
disco (reconstruir el directorio en lugar de parchearlo), pero su expresión es original:
código, interfaz, textos, nombre, logotipo y paleta.

## Reglas

1. **Sin ingeniería inversa** de productos de terceros. Del instalador aportado como referencia
   solo se identificó el formato contenedor (UDIF con un volumen HFS+), con la propia CLI
   de BlockSmith. No se extrajo, desensambló ni reutilizó ningún binario, recurso, texto o icono.
2. **Fuentes permitidas:** especificaciones y documentación públicas (ver tabla).
3. **Código GPL** (e2fsprogs, dislocker, smartmontools, apfsprogs…): solo como oráculo de
   pruebas o binario externo invocado. Nunca se copia ni se traduce.
4. **Marca:** no se menciona la marca de otros productos en la UI, los textos ni los recursos.
5. Cada módulo nuevo añade aquí las fuentes que consultó.

## Fuentes por módulo

| Módulo | Fuentes |
|---|---|
| io/udif | Descripción pública del trailer `koly` y la tabla `mish` |
| partition | UEFI Specification (GPT), documentación pública de APM y MBR |
| fs-hfsplus | Apple Technical Note TN1150 «HFS Plus Volume Format» |
| fs-apfs | Apple File System Reference (Apple Developer) |
| fs-ntfs | Documentación pública de la estructura de NTFS (proyecto Linux-NTFS, «NTFS Documentation»); compresión LZNT1 según la especificación abierta de Microsoft [MS-XCA]. `mkntfs`, `ntfs-3g`, `ntfsls` y `ntfscat` (ntfs-3g, GPL) solo como programas externos para crear y comprobar volúmenes en las pruebas; en la CI de Windows, `format`, `diskpart` y `chkdsk` del propio sistema como programas externos |
| fs-ext4 | Documentación del kernel Linux: ext4 Data Structures and Algorithms, jbd2. Hashes de los índices htree: MD4 (RFC 1320) y TEA (Wheeler y Needham, «TEA, a Tiny Encryption Algorithm»), comprobados contra `debugfs dx_hash`. `mkfs.ext4`, `debugfs` y `e2fsck` (e2fsprogs, GPL) solo como oráculos en las pruebas, invocados como programas externos |
| crypto-layers | LUKS On-Disk Format Specification 1.2.3 (LUKS1) y LUKS2 On-Disk Format Specification; IEEE 1619 (XTS) y RFC 6070 (vectores de prueba); documentación pública del formato de BitLocker («BitLocker Drive Encryption (BDE) format») y RFC 3610 (AES-CCM). `cryptsetup` (GPL) y la biblioteca `cryptography` de Python solo como oráculos en las pruebas, invocados como programas externos |
| smart | ATA/ATAPI Command Set (ACS) y SAT (ATA PASS-THROUGH), NVM Express Base Specification (log 0x02), documentación del formato JSON de `smartctl` (se invoca como programa externo, sin enlazar código GPL) |
| UI | Diseño propio (docs/design-system.md) |

Antes de publicar se recomienda una revisión legal.
