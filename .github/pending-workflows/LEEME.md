# Cambios pendientes en los workflows

GitHub no permite que la sesión automática modifique `.github/workflows/`. Para aplicar este cambio,
sustituye `.github/workflows/ci.yml` por `ci.yml` de esta carpeta (desde la web de GitHub: editar el
archivo y pegar el contenido) y borra esta carpeta.

Qué cambia: instala `ntfs-3g` y ejecuta `scripts/ci-ntfs-root.sh`, que corre con `sudo` las pruebas de
NTFS que montan volúmenes con ntfs-3g (FUSE). Sin este cambio esas pruebas se omiten en la CI de Linux;
la validación con `chkdsk` en Windows no lo necesita.
