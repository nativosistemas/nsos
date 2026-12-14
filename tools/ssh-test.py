#!/usr/bin/env python3
"""Prueba del cliente SSH (cell `ssh`, comando `ssh` de la consola; ver
docs/ssh.md) contra un servidor de verdad: paramiko, en el host.

Arranca nsos en QEMU con `test-consola`, una placa virtio-net, la red de
usuario (para nsos, el host es 10.0.2.2) y un disco virtio-blk nuevo (el
almacén, donde la consola guarda las claves conocidas), y teclea por el
puerto serie. Primer arranque:

1. `ssh` y `n` a la clave del servidor (que no conoce): no se conecta, y el
   servidor no ve ningún intento de entrar.
2. `ssh`: pregunta otra vez (un no no se guarda); `s` y tres contraseñas
   malas: «no pude entrar».
3. `ssh`: ya no pregunta; la contraseña buena, la shell contesta
   `eco: <línea>`; `~.` corta.
4. `claves` muestra la clave; otra vez `ssh` y `fin`: el servidor cierra
   la sesión.

Segundo arranque, con el mismo disco:

5. `claves` la sigue mostrando y `ssh` no pregunta.
6. El servidor cambia de clave: la consola avisa, muestra las dos huellas,
   no pregunta y no se conecta; el servidor no ve ningún intento de entrar.
7. `olvidar` y `ssh`: pregunta por la nueva; `s`, entra.

En cada caso la huella que muestra la consola tiene que ser la de la clave
del servidor, la contraseña no se ve en la pantalla y la consola sigue
viva después. Hace falta `pip install paramiko`.

    tools/ssh-test.py            # x86_64
    ARCH=aarch64 tools/ssh-test.py
"""

import base64
import hashlib
import os
import socket
import subprocess
import sys
import threading
import time

import paramiko
from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric import ed25519

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ARCH = os.environ.get("ARCH", "x86_64")
TIMEOUT = int(os.environ.get("TIMEOUT", "300"))
USER = "pablo"
PASSWORD = "secreta-larga"
# Las malas, que no aparecen en ningún otro texto.
BAD = [b"mala-uno", b"mala-dos", b"mala-tres"]


def host_key() -> paramiko.Ed25519Key:
    """Una clave ed25519 nueva (paramiko no las genera)."""
    pem = ed25519.Ed25519PrivateKey.generate().private_bytes(
        serialization.Encoding.PEM,
        serialization.PrivateFormat.OpenSSH,
        serialization.NoEncryption(),
    )
    import io
    return paramiko.Ed25519Key.from_private_key(io.StringIO(pem.decode()))


class Server(paramiko.ServerInterface):
    """Contraseña `PASSWORD` para `USER`; anota cada intento."""

    def __init__(self, log):
        self.log = log
        self.shell = threading.Event()

    def get_allowed_auths(self, username):
        return "password"

    def check_auth_password(self, username, password):
        self.log.append(("password", username, password))
        if username == USER and password == PASSWORD:
            return paramiko.AUTH_SUCCESSFUL
        return paramiko.AUTH_FAILED

    def check_channel_request(self, kind, chanid):
        return paramiko.OPEN_SUCCEEDED if kind == "session" else \
            paramiko.OPEN_FAILED_ADMINISTRATIVELY_PROHIBITED

    def check_channel_pty_request(self, *args):
        self.log.append(("pty", args[1]))
        return True

    def check_channel_shell_request(self, channel):
        self.shell.set()
        return True


def serve(sock, keys, attempts):
    """Atiende conexiones con la clave `keys[0]` (que se puede cambiar):
    cada una anota en `attempts` lo que pasó."""
    while True:
        try:
            conn, _ = sock.accept()
        except OSError:
            return
        log = []
        attempts.append(log)
        threading.Thread(target=session, args=(conn, keys[0], log), daemon=True).start()


def session(conn, key, log):
    t = paramiko.Transport(conn)
    t.add_server_key(key)
    srv = Server(log)
    try:
        t.start_server(server=srv)
        chan = t.accept(60)
        if chan is None:
            return
        if not srv.shell.wait(30):
            return
        chan.sendall(b"bienvenido\r\n")
        line = b""
        while True:
            b = chan.recv(256)
            if not b:
                log.append(("closed",))
                return
            for c in b:
                if c == 13:
                    log.append(("line", line))
                    if line == b"fin":
                        chan.sendall(b"chau desde el servidor\r\n")
                        chan.send_exit_status(0)
                        chan.close()
                        return
                    chan.sendall(b"eco: " + line + b"\r\n")
                    line = b""
                else:
                    line += bytes([c])
    except Exception as e:  # el cliente cortó: se anota y listo
        log.append(("error", repr(e)))
    finally:
        t.close()


def fingerprint(key) -> str:
    """La huella de OpenSSH (`ssh-keygen -l`)."""
    digest = hashlib.sha256(key.asbytes()).digest()
    return "SHA256:" + base64.b64encode(digest).decode().rstrip("=")


class Machine:
    """Un arranque de nsos en QEMU, con el teclado y la pantalla del puerto
    serie."""

    all = []

    def __init__(self, env, disk, attempts):
        Machine.all.append(self)
        self.attempts = attempts
        self.q = subprocess.Popen(
            [os.path.join(ROOT, "tools", "run-qemu.sh"),
             "-netdev", "user,id=n0", "-device", "virtio-net-pci,netdev=n0,romfile=",
             "-drive", f"if=none,id=alm,format=raw,file={disk}",
             "-device", "virtio-blk-pci,drive=alm"]
            + os.environ.get("QEMU_EXTRA", "").split(),
            env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
        self.out = bytearray()
        self.lock = threading.Lock()
        self.deadline = time.time() + TIMEOUT
        self.seen = 0
        threading.Thread(target=self.reader, daemon=True).start()

    def reader(self):
        while True:
            b = self.q.stdout.read1(4096)
            if not b:
                return
            with self.lock:
                self.out.extend(b)

    def text(self) -> str:
        with self.lock:
            return self.out.decode(errors="replace")

    def fail(self, msg):
        if self.q.poll() is None:
            self.q.kill()
        sys.stdout.write(self.text())
        print(f"intentos en el servidor: {self.attempts!r}")
        raise SystemExit(f"FALLO [ssh]: {msg}")

    def expect(self, text) -> bytes:
        if isinstance(text, str):
            text = text.encode()
        while time.time() < self.deadline:
            with self.lock:
                i = self.out.find(text, self.seen)
                if i >= 0:
                    got = bytes(self.out[self.seen:i + len(text)])
                    self.seen = i + len(text)
                    return got
            if self.q.poll() is not None:
                break
            time.sleep(0.05)
        self.fail(f"no apareció {text!r}")

    def type_(self, text):
        if isinstance(text, str):
            text = text.encode()
        for c in text:
            self.q.stdin.write(bytes([c]))
            self.q.stdin.flush()
            time.sleep(0.03)

    def finish(self) -> str:
        """`salir` y esperar que QEMU termine bien."""
        self.type_(b"eco sigo\r")
        self.expect(b"sigo")
        self.expect(b"nsos> ")
        self.type_(b"salir\r")
        self.expect(b"chau")
        try:
            status = self.q.wait(timeout=max(1, self.deadline - time.time()))
        except subprocess.TimeoutExpired:
            self.fail("QEMU no terminó")
        if status != 33:
            self.fail(f"QEMU salió con {status} (se esperaba 33)")
        return self.text()


def main() -> int:
    if ARCH == "aarch64":
        img = os.path.join(ROOT, "build", "nsos-aarch64-consola.img")
        cmdline = "test-consola semihosting"
    else:
        img = os.path.join(ROOT, "build", "nsos-consola.iso")
        cmdline = "test-consola"
    env = dict(os.environ, ARCH=ARCH, CMDLINE=cmdline, ISO=img)
    subprocess.run(
        [os.path.join(ROOT, "tools", "build-image.sh"), "debug"],
        env=env, check=True, stdout=subprocess.DEVNULL,
    )
    # Un disco vacío: el almacén lo formatea.
    disk = os.path.join(ROOT, "build", f"{ARCH}-ssh-disco.img")
    with open(disk, "wb") as f:
        f.truncate(4 * 1024 * 1024)
    key, key2 = host_key(), host_key()
    fpr, fpr2 = fingerprint(key), fingerprint(key2)
    keys = [key]
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.bind(("127.0.0.1", 0))
    sock.listen(4)
    port = sock.getsockname()[1]
    attempts = []
    threading.Thread(target=serve, args=(sock, keys, attempts), daemon=True).start()
    cmd = f"ssh {USER}@10.0.2.2 {port}\r"
    texts = []

    def asks(m, fp):
        """Pregunta por una clave que no conoce, con la huella `fp`."""
        got = m.expect("(s/n) ")
        if "no está en las claves conocidas".encode() not in got:
            m.fail(f"no dijo que la máquina es nueva: {got!r}")
        if fp.encode() not in got:
            m.fail(f"la huella no es {fp}: {got!r}")

    def known(m):
        """No pregunta: va directo a la contraseña."""
        got = m.expect("contraseña de pablo@10.0.2.2: ")
        if b"(s/n)" in got:
            m.fail(f"preguntó por una clave conocida: {got!r}")

    def no_password(m, i):
        time.sleep(0.5)
        if len(attempts) != i + 1 or any(e[0] == "password" for e in attempts[i]):
            m.fail(f"clave no aceptada, pero el servidor vio {attempts!r}")

    try:
        m = Machine(env, disk, attempts)
        m.expect(b"nsos> ")
        # Sin red no se usa: argumentos malos.
        m.type_(b"ssh pablo\r")
        m.expect("uso: ssh")
        m.expect(b"nsos> ")
        m.type_(b"claves\r")
        m.expect("no hay claves conocidas")
        m.expect(b"nsos> ")

        # 1. Clave rechazada.
        m.type_(cmd)
        asks(m, fpr)
        m.type_(b"n")
        m.expect("no aceptada")
        m.expect(b"nsos> ")
        no_password(m, 0)

        # 2. Pregunta otra vez (el no no se guardó); contraseña mala, tres
        # veces.
        m.type_(cmd)
        asks(m, fpr)
        m.type_(b"s")
        for i, pw in enumerate(BAD):
            got = m.expect("contraseña de pablo@10.0.2.2: ")
            if i > 0 and "equivocada".encode() not in got:
                m.fail(f"no dijo que estaba equivocada: {got!r}")
            m.type_(pw + b"\r")
        m.expect("no pude entrar")
        m.expect(b"nsos> ")
        pws = [e[2] for e in attempts[1] if e[0] == "password"]
        if pws != [b.decode() for b in BAD]:
            m.fail(f"el servidor recibió {pws!r}")

        # 3. Ya no pregunta; contraseña buena, la shell y `~.`.
        m.type_(cmd)
        known(m)
        m.type_(PASSWORD + "\r")
        m.expect("bienvenido")
        m.type_(b"hola mundo\r")
        m.expect("eco: hola mundo")
        m.type_(b"~.")
        m.expect("cortado con ~.")
        m.expect(b"nsos> ")

        # 4. `claves`, y el servidor cierra la sesión.
        m.type_(b"claves\r")
        got = m.expect(b"nsos> ")
        if f"10.0.2.2 {port} {fpr}".encode() not in got:
            m.fail(f"\"claves\" no muestra la clave: {got!r}")
        m.type_(cmd)
        known(m)
        m.type_(PASSWORD + "\r")
        m.expect("bienvenido")
        m.type_(b"fin\r")
        m.expect("chau desde el servidor")
        m.expect("conexión cerrada")
        m.expect(b"nsos> ")
        texts.append(m.finish())
        lines = [e[1] for e in attempts[2] if e[0] == "line"]
        if lines[:1] != [b"hola mundo"] or b"~." in b"".join(lines):
            m.fail(f"la shell recibió {lines!r}")
        if not any(e[0] == "pty" for e in attempts[2]):
            m.fail("no pidió una terminal (pty)")

        # 5. Otro arranque, el mismo disco: la clave sigue.
        m = Machine(env, disk, attempts)
        m.expect(b"nsos> ")
        m.type_(b"claves\r")
        got = m.expect(b"nsos> ")
        if f"10.0.2.2 {port} {fpr}".encode() not in got:
            m.fail(f"después de reiniciar, \"claves\" no muestra la clave: {got!r}")
        m.type_(cmd)
        known(m)
        m.type_(PASSWORD + "\r")
        m.expect("bienvenido")
        m.type_(b"fin\r")
        m.expect("conexión cerrada")
        m.expect(b"nsos> ")

        # 6. El servidor cambió de clave: avisa y no se conecta, sin
        # preguntar.
        keys[0] = key2
        n = len(attempts)
        m.type_(cmd)
        got = m.expect("no aceptada")
        for want in ["CUIDADO", fpr, fpr2, f"olvidar 10.0.2.2 {port}"]:
            if want.encode() not in got:
                m.fail(f"el aviso de clave cambiada no dice {want!r}: {got!r}")
        if b"(s/n)" in got:
            m.fail(f"preguntó por una clave cambiada: {got!r}")
        m.expect(b"nsos> ")
        no_password(m, n)

        # 7. `olvidar`: pregunta por la nueva, y entra.
        m.type_(f"olvidar 10.0.2.2 {port}\r")
        m.expect("olvidé la clave de 10.0.2.2")
        m.expect(b"nsos> ")
        m.type_(cmd)
        asks(m, fpr2)
        m.type_(b"s")
        m.expect("contraseña de pablo@10.0.2.2: ")
        m.type_(PASSWORD + "\r")
        m.expect("bienvenido")
        m.type_(b"fin\r")
        m.expect("conexión cerrada")
        m.expect(b"nsos> ")
        m.type_(b"claves\r")
        got = m.expect(b"nsos> ")
        if f"10.0.2.2 {port} {fpr2}".encode() not in got or fpr.encode() in got:
            m.fail(f"\"claves\" no tiene solo la clave nueva: {got!r}")
        texts.append(m.finish())
    finally:
        sock.close()
        for m in Machine.all:
            if m.q.poll() is None:
                m.q.kill()
    text = "".join(texts)
    sys.stdout.write(text)
    if PASSWORD in text or "secreta" in text:
        raise SystemExit("FALLO [ssh]: la contraseña se vio en la pantalla")
    for pw in BAD:
        if pw.decode() in text:
            raise SystemExit("FALLO [ssh]: una contraseña mala se vio en la pantalla")
    print(f"OK [ssh ({ARCH})]")
    return 0


if __name__ == "__main__":
    sys.exit(main())
