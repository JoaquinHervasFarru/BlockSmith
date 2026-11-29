// Recorrido completo en modo demostración (navegador + motor simulado).
// Uso: node app/e2e/demo.js <carpeta-capturas>   (requiere Playwright y `npm run dev` en marcha)
const { chromium } = require('playwright');
const BASE = process.env.BLOCKSMITH_URL || 'http://localhost:1420';
(async () => {
  const out = process.argv[2];
  const b = await chromium.launch();
  const p = await b.newPage({ viewport: { width: 1360, height: 900 } });
  const errors = [];
  p.on('console', m => { if (m.type() === 'error') errors.push(m.text()); });
  p.on('pageerror', e => errors.push(e.message));
  const step = async (name) => { await p.waitForTimeout(400); await p.screenshot({ path: `${out}/${name}.png`, fullPage: false }); console.log('✓', name, '→', p.url().split('#')[1]); };

  await p.goto(BASE + '/#/');
  await p.getByText('archivo-fotos.dmg').first().waitFor();
  await step('01-inicio');

  await p.getByRole('button', { name: /Abrir imagen/ }).click();
  await p.waitForURL(/#\/volumen\/\d+/);
  await p.getByRole('heading', { name: 'Copia de seguridad' }).waitFor();
  await step('02-volumen');

  await p.getByRole('button', { name: /Analizar volumen/ }).click();
  await p.waitForURL(/#\/trabajo\/\d+/);
  await p.waitForTimeout(900);
  await step('03-progreso');
  await p.waitForURL(/#\/sesion\/\d+/, { timeout: 15000 });
  await p.getByText('HFS_BTREE_KEY_ORDER').first().waitFor();
  await step('04-resultados');

  await p.getByRole('button', { name: 'Crítico' , exact: false }).first().click();
  await p.getByRole('button', { name: /Planificar reconstrucción/ }).click();
  await p.waitForURL(/#\/reconstruccion\/\d+$/, { timeout: 15000 });
  await p.getByText('Directorio antes y después').waitFor();
  // Expandir "Fotos" y "2023" en el árbol reconstruido
  const rebuilt = p.locator('.card', { hasText: 'Reconstruido' }).last();
  const row = (name) => rebuilt.locator('.tree__row', { has: p.locator('.tree__name', { hasText: new RegExp('^' + name + '$$') }) }).first();
  await row('Fotos').getByRole('button').click();
  await row('2023').getByRole('button').click();
  await row('Viaje Lisboa').getByRole('button').click();
  await rebuilt.getByText('IMG_4471.HEIC').waitFor();
  await step('05-comparacion');
  await p.locator('.tree-pane').last().screenshot({ path: `${out}/05b-arbol.png` });

  await p.getByRole('link', { name: /Exportar imagen reparada/ }).click();
  await p.waitForURL(/exportar/);
  await p.waitForFunction(() => document.querySelector('input[aria-label="Ruta de la imagen reparada"]')?.value.length > 0);
  await step('06-exportar');
  await p.getByRole('button', { name: /Exportar y verificar/ }).click();
  await p.waitForURL(/exportar\?trabajo=/, { timeout: 15000 });
  await p.getByText(/Verificada/).waitFor();
  await step('07-exportada');

  await p.goto(BASE + '/#/historial');
  await p.getByRole('heading', { name: 'Historial' }).waitFor();
  await p.waitForTimeout(300);
  await step('08-historial');

  await p.goto(BASE + '/#/ajustes');
  await p.getByRole('button', { name: 'Oscuro' }).last().click();
  await p.getByRole('button', { name: /Guardar/ }).click();
  await p.getByText('Ajustes guardados.').waitFor();
  await step('09-ajustes-oscuro');
  await p.goto(BASE + '/#/');
  await step('10-inicio-oscuro');

  // Cancelación de un trabajo
  await p.goto(BASE + '/#/volumen/1');
  await p.getByRole('button', { name: /Analizar volumen/ }).click();
  await p.getByRole('button', { name: /Cancelar/ }).click();
  await p.getByText('No se ha modificado nada').waitFor();
  await step('11-cancelado');

  // Salud de los discos (F4)
  await p.goto(BASE + '/#/salud');
  await p.getByText('WDC WD40EFRX-68N32N0').waitFor();
  await step('12-salud');
  await p.getByRole('link', { name: /WDC WD40EFRX/ }).click();
  await p.waitForURL(/#\/disco\/3/);
  await p.getByText('Atributos S.M.A.R.T.').waitFor();
  await p.getByText('Sectores reasignados y pendientes').waitFor();
  await step('13-disco');
  await p.goto(BASE + '/#/alertas');
  await p.getByText('Abiertas (3)').waitFor();
  await p.getByRole('button', { name: /Confirmar/ }).first().click();
  await p.getByText('Abiertas (2)').waitFor();
  await p.getByLabel('Temperatura alta: A partir de').fill('55');
  await p.getByRole('button', { name: /Guardar reglas/ }).click();
  await p.getByText('Reglas guardadas').waitFor();
  await step('14-alertas');
  await p.goto(BASE + '/#/salud');
  await p.getByRole('button', { name: /Leer ahora/ }).click();
  await p.waitForURL(/#\/salud$/, { timeout: 15000 });
  await p.getByText(/Última lectura hace un momento por la app/).waitFor();
  await step('15-salud-leida');

  // Escritura directa (F5): transacción interrumpida → revertir
  await p.goto(BASE + '/#/');
  await p.getByText(/escritura directa interrumpida en «Fotos 2019»/).waitFor();
  await step('16-aviso-interrumpida');
  await p.getByRole('link', { name: /Revisar: revertir o completar/ }).click();
  await p.getByText('Interrumpida').first().waitFor();
  await step('17-transacciones');
  await p.getByRole('button', { name: /^Revertir$/ }).click();
  await p.getByRole('alertdialog').getByRole('button', { name: 'Revertir' }).click();
  await p.waitForURL(/#\/transacciones$/, { timeout: 15000 });
  await p.getByText('Revertida').waitFor();
  await step('18-revertida');

  // Asistente: analizar → planificar → reparar en el origen
  await p.goto(BASE + '/#/');
  await p.getByRole('link', { name: /Copia de seguridad/ }).first().click();
  await p.getByRole('button', { name: /Analizar volumen/ }).click();
  await p.waitForURL(/#\/sesion\/\d+/, { timeout: 15000 });
  await p.getByRole('button', { name: /Planificar reconstrucción/ }).click();
  await p.waitForURL(/#\/reconstruccion\/\d+$/, { timeout: 15000 });
  await p.getByRole('link', { name: /Reparar en el origen/ }).click();
  await p.getByText('1 · Comprobaciones previas').waitFor();
  const repairBtn = p.getByRole('button', { name: /^Reparar en el origen$/ });
  if (await repairBtn.isEnabled()) throw new Error('el botón debe estar desactivado sin confirmar');
  await p.getByLabel('Nombre del volumen para confirmar').fill('Copia de seguridad');
  await p.getByText(/Entiendo que se modificará el origen/).click();
  await step('19-asistente');
  await repairBtn.click();
  await p.waitForURL(/aplicar\?trabajo=/, { timeout: 20000 });
  await p.getByText(/Reparado y verificado/).waitFor();
  await step('20-reparado');

  // Volumen cifrado: bloqueado → clave mala → desbloqueo → análisis; exportación cifrada por defecto.
  await p.goto(BASE + '/#/');
  await p.getByRole('link', { name: /Volumen cifrado/ }).first().click();
  await p.getByText('Cifrado · LUKS2').waitFor();
  if (await p.getByRole('button', { name: /Analizar volumen/ }).count()) throw new Error('bloqueado no debe ofrecer analizar');
  await step('21-cifrado-bloqueado');
  await p.getByRole('button', { name: /Desbloquear…/ }).click();
  await p.getByLabel('Contraseña', { exact: true }).fill('no es esta');
  await p.getByRole('button', { name: /^Desbloquear$/ }).click();
  await p.getByRole('alert').getByText(/no es correcta/).waitFor();
  await step('22-clave-incorrecta');
  await p.getByLabel('Contraseña', { exact: true }).fill('blocksmith');
  await p.getByRole('button', { name: /^Desbloquear$/ }).click();
  await p.getByRole('heading', { name: 'Disco externo' }).waitFor();
  await p.getByText('Desbloqueado en esta sesión').waitFor();
  await step('23-desbloqueado');
  await p.getByRole('button', { name: /Analizar volumen/ }).click();
  await p.waitForURL(/#\/sesion\/\d+/, { timeout: 15000 });
  await p.getByRole('button', { name: /Planificar reconstrucción/ }).click();
  await p.waitForURL(/#\/reconstruccion\/\d+$/, { timeout: 15000 });
  await p.getByRole('link', { name: /Exportar/ }).first().click();
  await p.getByText(/la copia sale/).waitFor();
  await p.getByText('Exportar sin cifrar (solo el volumen descifrado)').click();
  await p.getByRole('alertdialog').getByText('¿Exportar sin cifrar?').waitFor();
  await step('24-exportar-en-claro');
  await p.getByRole('button', { name: 'Cancelar' }).click();
  if (await p.getByText(/quedará/).count()) throw new Error('cancelar no debe activar la exportación en claro');

  // Vista 16: copia secundaria dañada → reparar desde la primaria con confirmación.
  await p.goto(BASE + '/#/cifrado');
  await p.getByText('Dañada', { exact: true }).waitFor();
  await step('25-cabeceras');
  await p.getByRole('button', { name: /Reparar con la otra copia/ }).click();
  const fix = p.getByRole('button', { name: /^Reparar la cabecera$/ });
  if (await fix.isEnabled()) throw new Error('reparar debe exigir el nombre');
  await p.getByLabel('Nombre del volumen para confirmar').fill('Disco externo');
  await step('26-confirmar-reparacion');
  await fix.click();
  await p.waitForURL(/#\/cifrado\?trabajo=/, { timeout: 15000 });
  await p.getByRole('heading', { name: 'Cabecera reparada' }).waitFor();
  if (await p.getByText('Dañada', { exact: true }).count()) throw new Error('tras reparar no debe quedar ninguna copia dañada');
  await step('27-cabecera-reparada');

  // BitLocker: la clave de recuperación se valida grupo a grupo antes de enviarla.
  await p.goto(BASE + '/#/volumen/5');
  await p.getByText('Cifrado · BitLocker').waitFor();
  await p.getByRole('button', { name: /Desbloquear…/ }).click();
  await p.getByRole('button', { name: /Clave de recuperación/ }).click();
  const rk = p.getByLabel('Clave de recuperación', { exact: true });
  await rk.fill('000011000022000034');
  await p.getByText('El grupo 3 no es válido').waitFor();
  if (await p.getByRole('button', { name: /^Desbloquear$/ }).isEnabled()) throw new Error('una clave mal tecleada no debe enviarse');
  await step('28-bitlocker-clave-mal-tecleada');
  await rk.fill('000011000022000033000044000055000066000077000088');
  if ((await rk.inputValue()) !== '000011-000022-000033-000044-000055-000066-000077-000088') throw new Error('debe insertar los guiones');
  await p.getByRole('button', { name: /^Desbloquear$/ }).click();
  await p.getByRole('heading', { name: 'Datos' }).waitFor();
  await p.getByText('Desbloqueado en esta sesión').waitFor();
  await step('29-bitlocker-desbloqueado');

  console.log(errors.length ? 'ERRORES:\n' + errors.join('\n') : 'SIN ERRORES DE CONSOLA');
  await b.close();
})().catch(e => { console.error('FALLO:', e.message); process.exit(1); });
