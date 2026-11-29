"""E2E de volúmenes cifrados en la app real (tauri-driver).

Uso: python3 real_crypto.py <app> <imagen-luks2> <contraseña> <carpeta-capturas>

La imagen es un volumen HFS+ dañado cifrado con LUKS2 (scripts/ci-e2e-linux.sh la crea
con cryptsetup). Antes de abrirla se daña la copia secundaria de la cabecera para
probar la vista 16. Recorre: volumen bloqueado → contraseña incorrecta → desbloqueo →
análisis → plan → exportación cifrada y verificada → reparación de la cabecera; al
final, cryptsetup confirma que la cabecera reparada es válida."""
import base64, json, shutil, subprocess, sys, time, urllib.request

APP, IMAGE, PASSWORD, OUT = sys.argv[1:5]
BASE = "http://127.0.0.1:4444"
ELEM = "element-6066-11e4-a52e-4f735466cecf"


def req(method, path, body=None):
    data = json.dumps(body).encode() if body is not None else None
    r = urllib.request.Request(BASE + path, data=data, method=method, headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(r, timeout=120) as resp:
        return json.loads(resp.read() or b"{}").get("value")


# Copia secundaria de la cabecera LUKS2 dañada (la primaria queda intacta).
with open(IMAGE, "r+b") as f:
    f.seek(16384 + 700)
    f.write(b"\x55" * 100)

sid = req("POST", "/session", {"capabilities": {"alwaysMatch": {"tauri:options": {"application": APP}}}})["sessionId"]
S = f"/session/{sid}"


def js(script, *args):
    return req("POST", f"{S}/execute/sync", {"script": script, "args": list(args)})


def js_async(script, *args):
    return req("POST", f"{S}/execute/async", {"script": script, "args": list(args)})


def shot(name):
    png = req("GET", f"{S}/screenshot")
    open(f"{OUT}/{name}.png", "wb").write(base64.b64decode(png))
    print("✓", name, js("return location.hash"))


def wait(cond, what, timeout=90):
    t0 = time.time()
    while time.time() - t0 < timeout:
        try:
            v = cond()
            if v:
                return v
        except Exception:
            pass
        time.sleep(0.3)
    shot("fallo")
    raise SystemExit(f"FALLO esperando: {what} (url={js('return location.hash')})")


def find(xpath):
    return req("POST", f"{S}/element", {"using": "xpath", "value": xpath})[ELEM]


def click(xpath, what):
    el = wait(lambda: find(xpath), what)
    req("POST", f"{S}/element/{el}/click", {})


def type_into(xpath, text, what):
    el = wait(lambda: find(xpath), what)
    req("POST", f"{S}/element/{el}/clear", {})
    req("POST", f"{S}/element/{el}/value", {"text": text})


def has(text):
    return js("return document.body.innerText.toLowerCase().includes(arguments[0].toLowerCase())", text)


def button(label):
    return f"//button[normalize-space()='{label}']"


try:
    wait(lambda: has("Imágenes de disco"), "pantalla de inicio")
    vol = js_async("""const cb = arguments[arguments.length - 1];
        window.__TAURI_INTERNALS__.invoke('open_image', { path: arguments[0] })
          .then(s => cb(s.volumes[0].id)).catch(e => cb('ERR ' + e));""", IMAGE)
    assert isinstance(vol, int), vol
    js("location.hash = arguments[0]", f"#/volumen/{vol}")
    wait(lambda: has("Cifrado · LUKS2"), "tarjeta de cifrado")
    assert has("Volumen cifrado") and not has("Analizar volumen"), "bloqueado no debe ofrecer el análisis"
    shot("c01-bloqueado")

    click("//button[contains(., 'Desbloquear…')]", "botón Desbloquear…")
    pwd = "//input[@aria-label='Contraseña']"
    type_into(pwd, "no es esta", "campo de contraseña")
    click(button("Desbloquear"), "enviar contraseña")
    wait(lambda: has("no es correcta"), "aviso de contraseña incorrecta")
    shot("c02-clave-incorrecta")
    type_into(pwd, PASSWORD, "campo de contraseña")
    click(button("Desbloquear"), "enviar contraseña buena")
    wait(lambda: has("Desbloqueado en esta sesión"), "volumen desbloqueado")
    assert has("BlockSmith Test"), "debe mostrarse el nombre del volumen descifrado"
    shot("c03-desbloqueado")

    click(button("Analizar volumen"), "Analizar volumen")
    wait(lambda: "#/sesion/" in js("return location.hash"), "resultados del análisis")
    click("//button[contains(., 'Planificar reconstrucción')]", "Planificar")
    wait(lambda: js("return /#\\/reconstruccion\\/\\d+$/.test(location.hash)"), "plan")
    click("//a[contains(., 'Exportar')]", "Exportar")
    wait(lambda: has("la copia sale"), "aviso de exportación cifrada")
    wait(lambda: js("return (document.querySelector('input[aria-label=\"Ruta de la imagen reparada\"]')||{}).value"), "ruta")
    out_path = js("return document.querySelector('input[aria-label=\"Ruta de la imagen reparada\"]').value")
    click("//button[contains(., 'Exportar y verificar')]", "Exportar y verificar")
    wait(lambda: has("Verificada: el volumen reparado no tiene problemas"), "exportación verificada", timeout=180)
    shot("c04-exportada-cifrada")
    with open(IMAGE, "rb") as a, open(out_path, "rb") as b:
        assert a.read(64 << 10)[:16384] == b.read(64 << 10)[:16384], "la exportación debe conservar la cabecera"
    print("RUTA_SALIDA", out_path)

    js("location.hash = '#/cifrado'")
    wait(lambda: has("Reparar con la otra copia"), "copia dañada en la vista 16")
    shot("c05-cabecera-danada")
    click(button("Reparar con la otra copia"), "Reparar con la otra copia")
    type_into("//input[@aria-label='Nombre del volumen para confirmar']", "BlockSmith Test", "confirmación")
    click(button("Reparar la cabecera"), "Reparar la cabecera")
    wait(lambda: has("Cabecera reparada"), "cabecera reparada", timeout=120)
    assert not js("return [...document.querySelectorAll('.badge')].some(b => b.textContent.trim() === 'Dañada')")
    shot("c06-cabecera-reparada")

    if shutil.which("cryptsetup"):
        dump = subprocess.run(["cryptsetup", "luksDump", IMAGE], capture_output=True, text=True)
        assert dump.returncode == 0, dump.stderr
        # Con la primaria borrada, cryptsetup solo puede leer la secundaria reparada.
        probe = IMAGE + ".solo-secundaria"
        shutil.copyfile(IMAGE, probe)
        with open(probe, "r+b") as f:
            f.write(b"\0" * 4096)
        dump = subprocess.run(["cryptsetup", "luksDump", probe], capture_output=True, text=True)
        assert dump.returncode == 0, f"cryptsetup no acepta la copia reparada: {dump.stderr}"
        print("✓ cryptsetup acepta la cabecera secundaria reparada")
finally:
    req("DELETE", S)
