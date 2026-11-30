"""E2E de ext4 en la app real (tauri-driver): análisis, plan con lost+found, reparación
en el origen verificada por e2fsck y deshacer hasta la imagen original exacta.

La imagen la prepara ci-e2e-linux.sh con mkfs.ext4 y la daña con debugfs (una carpeta
desconectada y un contador de enlaces incorrecto); además deja pendiente en el journal la
creación de /nuevo/desde-journal.txt. El volumen se llama BSEXT4.
Uso: python3 real_ext4.py <app> <imagen> <carpeta-capturas>"""
import base64, hashlib, json, subprocess, sys, time, urllib.request

APP, IMAGE, OUT = sys.argv[1:4]
BASE = "http://127.0.0.1:4444"
ELEM = "element-6066-11e4-a52e-4f735466cecf"
sha = lambda: hashlib.sha256(open(IMAGE, "rb").read()).hexdigest()
ORIGINAL = sha()
e2fsck_ok = lambda: subprocess.run(["e2fsck", "-fn", IMAGE], capture_output=True).returncode == 0
journal_file = lambda: subprocess.run(["debugfs", "-R", "cat /nuevo/desde-journal.txt", IMAGE], capture_output=True).stdout

def req(method, path, body=None):
    data = json.dumps(body).encode() if body is not None else None
    r = urllib.request.Request(BASE + path, data=data, method=method, headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(r, timeout=120) as resp:
        return json.loads(resp.read() or b"{}").get("value")

S = "/session/" + req("POST", "/session", {"capabilities": {"alwaysMatch": {"tauri:options": {"application": APP}}}})["sessionId"]
js = lambda script, *a: req("POST", f"{S}/execute/sync", {"script": script, "args": list(a)})
has = lambda t: js("return document.body.innerText.toLowerCase().includes(arguments[0].toLowerCase())", t)

def shot(name):
    open(f"{OUT}/{name}.png", "wb").write(base64.b64decode(req("GET", f"{S}/screenshot")))
    print("✓", name, js("return location.hash"))

def wait(cond, what, timeout=60):
    t0 = time.time()
    while time.time() - t0 < timeout:
        try:
            if cond():
                return
        except Exception:
            pass
        time.sleep(0.3)
    shot("fallo")
    raise SystemExit(f"FALLO esperando: {what} (url={js('return location.hash')})")

def click(xpath, what):
    box = {}
    wait(lambda: box.update(v=req("POST", f"{S}/element", {"using": "xpath", "value": xpath})[ELEM]) or True, what)
    req("POST", f"{S}/element/{box['v']}/click", {})

def type_(xpath, text):
    el = req("POST", f"{S}/element", {"using": "xpath", "value": xpath})[ELEM]
    req("POST", f"{S}/element/{el}/value", {"text": text})

try:
    assert not e2fsck_ok(), "e2fsck debe ver el daño de partida"
    assert not journal_file(), "el archivo del journal aún no existe"
    wait(lambda: has("Imágenes de disco"), "inicio")
    vol = req("POST", f"{S}/execute/async", {"script": """const cb = arguments[arguments.length - 1];
        window.__TAURI_INTERNALS__.invoke('open_image', { path: arguments[0] }).then(s => cb(s.volumes[0].id)).catch(e => cb('ERR ' + e));""", "args": [IMAGE]})
    assert isinstance(vol, int), vol
    js("location.hash = '#/volumen/' + arguments[0]", vol)
    wait(lambda: has("BSEXT4") and has("ext4"), "detalle del volumen ext4")
    shot("01-volumen")

    click("//button[contains(., 'Analizar volumen')]", "analizar")
    wait(lambda: "/sesion/" in js("return location.hash"), "análisis")
    wait(lambda: has("EXT4_DIR_DISCONNECTED") and has("EXT4_LINK_COUNT"), "hallazgos de ext4")
    assert has("EXT4_JOURNAL_PENDING") and has("aplicada sobre una copia"), "journal pendiente"
    assert has("Inodos en uso"), "estadísticas propias de ext4"
    shot("02-resultados")

    click("//button[contains(., 'Planificar reconstrucción')]", "planificar")
    wait(lambda: js("return /#\\/reconstruccion\\/\\d+$/.test(location.hash)"), "plan")
    wait(lambda: has("lost+found") and has("Journal aplicado"), "árbol reconstruido y journal aplicado")
    time.sleep(0.8)
    shot("03-comparacion")

    click("//a[contains(., 'Reparar en el origen')]", "asistente")
    wait(lambda: has("Comprobaciones previas") and has("Sin permisos especiales"), "comprobaciones")
    type_("//input[@aria-label='Nombre del volumen para confirmar']", "BSEXT4")
    click("//label[contains(., 'Entiendo que se modificará')]/input", "casilla")
    shot("04-asistente")
    click("//button[normalize-space(.)='Reparar en el origen']", "reparar")
    wait(lambda: has("Reparado y verificado"), "reparación verificada", 120)
    shot("05-reparado")
    assert e2fsck_ok(), "e2fsck da el volumen reparado por sano"
    print("✓ e2fsck -fn: el volumen reparado está limpio")
    assert journal_file().startswith(b"solo existo en el journal"), "el archivo del journal se escribió"
    print("✓ el archivo que solo estaba en el journal está en el volumen")

    js("location.hash = '#/transacciones'")
    click("//button[contains(., 'Deshacer')]", "deshacer")
    wait(lambda: js("return !!document.querySelector('[role=alertdialog]')"), "diálogo de confirmación")
    click("//div[@role='alertdialog']//button[normalize-space(.)='Deshacer']", "confirmar deshacer")
    wait(lambda: has("Revertida"), "deshecha", 90)
    shot("06-deshecha")
    assert sha() == ORIGINAL, "deshacer debe devolver la imagen original exacta"
    print("✓ la imagen vuelve a ser idéntica a la original (SHA-256)")
finally:
    req("DELETE", S)
