#!/usr/bin/env python3
"""Prueba de la consola interactiva (cell `consola`, docs/consola.md) y de
la red (cell `red`, docs/red.md).

Arranca nsos en QEMU con `test-consola`, espera el prompt y teclea
comandos por el puerto serie, de a un byte (como una persona: la FIFO del
UART es chica y el kernel la mira cada 10 ms). Comprueba las respuestas,
que la edición funcione, que la salida de la consola no lleve el prefijo
`[consola]` y que nsos termine bien después de `salir`.

Red: QEMU arranca con una placa virtio-net y la red de usuario (para nsos,
el host es 10.0.2.2). Un servidor TCP en el host contesta `eco: <línea>` y
600 bytes más (varios segmentos), y la consola le manda una línea con `tcp`.

    tools/terminal-test.py            # x86_64
    ARCH=aarch64 tools/terminal-test.py
"""

import os
import socket
import subprocess
import sys
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ARCH = os.environ.get("ARCH", "x86_64")
TIMEOUT = int(os.environ.get("TIMEOUT", "120"))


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
    # Servidor de eco en el host, en un puerto libre.
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", 0))
    srv.listen(1)
    port = srv.getsockname()[1]
    served = []

    def serve():
        conn, _ = srv.accept()
        with conn:
            data = b""
            while b"\n" not in data:
                chunk = conn.recv(256)
                if not chunk:
                    break
                data += chunk
            served.append(data)
            # Más que un segmento: con un MSS demasiado grande, el host
            # mandaría tramas que no entran en un mensaje y no llegarían.
            conn.sendall(b"eco: " + data + b"." * 600 + b"fin\n")

    threading.Thread(target=serve, daemon=True).start()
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
    seen = 0  # lo ya comprobado

    def expect(text: bytes) -> bytes:
        nonlocal seen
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
        sys.stdout.write(out.decode(errors="replace"))
        raise SystemExit(f"FALLO [consola]: no apareció {text!r}")

    def type_(text: bytes):
        for c in text:
            q.stdin.write(bytes([c]))
            q.stdin.flush()
            time.sleep(0.03)

    try:
        expect(b"nsos> ")
        type_(b"eco hola mundo\r")
        got = expect(b"nsos> ")
        if b"\nhola mundo" not in got.replace(b"\r", b""):
            raise SystemExit(f"FALLO [consola]: eco: {got!r}")
        # Borrar: "ecx" + DEL + "o" es "eco".
        type_(b"ecx\x7fo borrado\r")
        got = expect(b"nsos> ")
        if b"\nborrado" not in got.replace(b"\r", b""):
            raise SystemExit(f"FALLO [consola]: borrar: {got!r}")
        type_(b"ayuda\r")
        got = expect(b"nsos> ")
        if b"salir" not in got:
            raise SystemExit(f"FALLO [consola]: ayuda: {got!r}")
        type_(b"tiempo\r")
        expect("nsos arrancó hace".encode())
        expect(b"nsos> ")
        # La red de usuario de QEMU da la dirección y el servidor de nombres
        # por DHCP (puede tardar un momento en llegar).
        for _ in range(20):
            type_(b"red\r")
            got = expect(b"nsos> ").replace(b"\r", b"")
            if "todavía ninguna".encode() not in got:
                break
            time.sleep(0.5)
        for want in ["dirección: 10.0.2.15/24 (DHCP)", "puerta de enlace: 10.0.2.2\n",
                     "servidor de nombres: 10.0.2.3 (DHCP)"]:
            if want.encode() not in got:
                raise SystemExit(f"FALLO [consola]: red: {got!r}")
        type_(f"tcp 10.0.2.2 {port} hola red\r".encode())
        expect(b"conectado")
        got = expect(b"nsos> ")
        if b"eco: hola red\n" + b"." * 600 + b"fin" not in got.replace(b"\r", b""):
            raise SystemExit(f"FALLO [consola]: tcp: {got!r}")
        type_(b"xyz\r")
        expect('no conozco "xyz"'.encode())
        expect(b"nsos> ")
        type_(b"salir\r")
        expect(b"chau")
        status = q.wait(timeout=max(1, deadline - time.time()))
    except subprocess.TimeoutExpired:
        q.kill()
        raise SystemExit("FALLO [consola]: QEMU no terminó")
    finally:
        if q.poll() is None:
            q.kill()
    text = out.decode(errors="replace")
    sys.stdout.write(text)
    if "[consola]" in text:
        raise SystemExit("FALLO [consola]: la salida de la consola salió con prefijo")
    if served != [b"hola red\n"]:
        raise SystemExit(f"FALLO [consola]: el servidor recibió {served!r}")
    if status != 33:
        raise SystemExit(f"FALLO [consola]: QEMU salió con {status} (se esperaba 33)")
    print(f"OK [consola ({ARCH})]")
    return 0


if __name__ == "__main__":
    sys.exit(main())
