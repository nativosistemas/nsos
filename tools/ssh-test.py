#!/usr/bin/env python3
"""Prueba del cliente SSH (cell `ssh`, comando `ssh` de la consola; ver
docs/ssh.md) contra un servidor de verdad: paramiko, en el host.

Arranca nsos en QEMU con `test-consola`, una placa virtio-net y la red de
usuario (para nsos, el host es 10.0.2.2), y teclea por el puerto serie:

1. `ssh` y `n` a la clave del servidor: no se conecta, y el servidor no
   ve ningún intento de entrar.
2. `ssh`, `s` y tres contraseñas malas: «no pude entrar».
3. `ssh`, `s`, la contraseña buena: la shell contesta `eco: <línea>`; `~.`
   corta.
4. Otra vez, y `fin`: el servidor cierra la sesión.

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


def serve(sock, key, attempts):
    """Atiende conexiones: cada una anota en `attempts` lo que pasó."""
    while True:
        try:
            conn, _ = sock.accept()
        except OSError:
            return
        log = []
        attempts.append(log)
        threading.Thread(target=session, args=(conn, key, log), daemon=True).start()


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
    key = host_key()
    blob = key.asbytes()
    fpr = "SHA256:" + base64.b64encode(hashlib.sha256(blob).digest()).decode().rstrip("=")
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.bind(("127.0.0.1", 0))
    sock.listen(4)
    port = sock.getsockname()[1]
    attempts = []
    threading.Thread(target=serve, args=(sock, key, attempts), daemon=True).start()

    q = subprocess.Popen(
        [os.path.join(ROOT, "tools", "run-qemu.sh"),
         "-netdev", "user,id=n0", "-device", "virtio-net-pci,netdev=n0,romfile="]
        + os.environ.get("QEMU_EXTRA", "").split(),
        env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    out = bytearray()
    lock = threading.Lock()

    def reader():
        while True:
            b = q.stdout.read1(4096)
            if not b:
                return
            with lock:
                out.extend(b)

    threading.Thread(target=reader, daemon=True).start()
    deadline = time.time() + TIMEOUT
    seen = 0

    def fail(msg):
        sys.stdout.write(out.decode(errors="replace"))
        print(f"intentos en el servidor: {attempts!r}")
        raise SystemExit(f"FALLO [ssh]: {msg}")

    def expect(text) -> bytes:
        nonlocal seen
        if isinstance(text, str):
            text = text.encode()
        while time.time() < deadline:
            with lock:
                i = out.find(text, seen)
                if i >= 0:
                    got = bytes(out[seen:i + len(text)])
                    seen = i + len(text)
                    return got
            if q.poll() is not None:
                break
            time.sleep(0.05)
        fail(f"no apareció {text!r}")

    def type_(text):
        if isinstance(text, str):
            text = text.encode()
        for c in text:
            q.stdin.write(bytes([c]))
            q.stdin.flush()
            time.sleep(0.03)

    cmd = f"ssh {USER}@10.0.2.2 {port}\r"

    def hostkey():
        got = expect("(s/n) ")
        if fpr.encode() not in got:
            fail(f"la huella no es {fpr}: {got!r}")

    try:
        expect(b"nsos> ")
        # Sin red no se usa: argumentos malos.
        type_(b"ssh pablo\r")
        expect("uso: ssh")
        expect(b"nsos> ")

        # 1. Clave rechazada.
        type_(cmd)
        hostkey()
        type_(b"n")
        expect("no aceptada")
        expect(b"nsos> ")
        time.sleep(0.5)
        if len(attempts) != 1 or any(e[0] == "password" for e in attempts[0]):
            fail(f"clave rechazada, pero el servidor vio {attempts!r}")

        # 2. Contraseña mala, tres veces.
        type_(cmd)
        hostkey()
        type_(b"s")
        for i, pw in enumerate(BAD):
            got = expect("contraseña de pablo@10.0.2.2: ")
            if i > 0 and "equivocada".encode() not in got:
                fail(f"no dijo que estaba equivocada: {got!r}")
            type_(pw + b"\r")
        got = expect("no pude entrar")
        expect(b"nsos> ")
        pws = [e[2] for e in attempts[1] if e[0] == "password"]
        if pws != [b.decode() for b in BAD]:
            fail(f"el servidor recibió {pws!r}")

        # 3. Contraseña buena, la shell y `~.`.
        type_(cmd)
        hostkey()
        type_(b"s")
        expect("contraseña de pablo@10.0.2.2: ")
        type_(PASSWORD + "\r")
        expect("bienvenido")
        type_(b"hola mundo\r")
        expect("eco: hola mundo")
        type_(b"~.")
        expect("cortado con ~.")
        expect(b"nsos> ")

        # 4. El servidor cierra la sesión.
        type_(cmd)
        hostkey()
        type_(b"s")
        expect("contraseña de pablo@10.0.2.2: ")
        type_(PASSWORD + "\r")
        expect("bienvenido")
        type_(b"fin\r")
        expect("chau desde el servidor")
        expect("conexión cerrada")
        expect(b"nsos> ")

        # La consola sigue viva.
        type_(b"eco sigo\r")
        expect(b"sigo")
        expect(b"nsos> ")
        type_(b"salir\r")
        expect(b"chau")
        status = q.wait(timeout=max(1, deadline - time.time()))
    except subprocess.TimeoutExpired:
        q.kill()
        fail("QEMU no terminó")
    finally:
        if q.poll() is None:
            q.kill()
        sock.close()
    text = out.decode(errors="replace")
    sys.stdout.write(text)
    if PASSWORD in text or "secreta" in text:
        raise SystemExit("FALLO [ssh]: la contraseña se vio en la pantalla")
    for pw in BAD:
        if pw.decode() in text:
            raise SystemExit("FALLO [ssh]: una contraseña mala se vio en la pantalla")
    lines = [e[1] for e in attempts[2] if e[0] == "line"]
    if lines[:1] != [b"hola mundo"] or b"~." in b"".join(lines):
        raise SystemExit(f"FALLO [ssh]: la shell recibió {lines!r}")
    if not any(e[0] == "pty" for e in attempts[2]):
        raise SystemExit("FALLO [ssh]: no pidió una terminal (pty)")
    if status != 33:
        raise SystemExit(f"FALLO [ssh]: QEMU salió con {status} (se esperaba 33)")
    print(f"OK [ssh ({ARCH})]")
    return 0


if __name__ == "__main__":
    sys.exit(main())
