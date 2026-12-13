#!/usr/bin/env python3
"""Prueba de la consola interactiva (cell `consola`, docs/consola.md) y de
la red (cell `red`, docs/red.md).

Arranca nsos en QEMU con `test-consola`, espera el prompt y teclea
comandos por el puerto serie, de a un byte (como una persona: la FIFO del
UART es chica y el kernel la mira cada 10 ms). Comprueba las respuestas,
que la edición funcione, que la salida de la consola no lleve el prefijo
`[consola]` y que nsos termine bien después de `salir`.

Red: QEMU arranca con una placa virtio-net y la red de usuario (para nsos,
el host es 10.0.2.2). `red` pide la dirección por DHCP al servidor de QEMU
(10.0.2.15/24). Un servidor TCP en el host contesta `eco: <línea>` y 600
bytes más (varios segmentos), y la consola le manda una línea con `tcp`.

DNS: un servidor DNS en el host, en 127.0.0.1:53 (10.0.2.2:53 para nsos),
conoce `nsos.prueba` (que es 10.0.2.2) y contesta NXDOMAIN a lo demás. La
consola lo usa con `dns <nombre> 10.0.2.2`. Escuchar en el puerto 53 pide
root o `sysctl net.ipv4.ip_unprivileged_port_start=53` (lo hace la CI);
sin eso, esa parte se saltea con un aviso.

    tools/terminal-test.py            # x86_64
    ARCH=aarch64 tools/terminal-test.py
"""

import os
import socket
import struct
import subprocess
import sys
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ARCH = os.environ.get("ARCH", "x86_64")
TIMEOUT = int(os.environ.get("TIMEOUT", "120"))


# Lo que sabe el servidor DNS de la prueba.
DNS_NAMES = {b"nsos.prueba": bytes([10, 0, 2, 2])}


def dns_answer(q: bytes) -> bytes | None:
    """La respuesta a una consulta: un registro A si conoce el nombre,
    NXDOMAIN si no."""
    if len(q) < 12:
        return None
    labels, i = [], 12
    while i < len(q) and q[i] != 0:
        n = q[i]
        labels.append(q[i + 1:i + 1 + n])
        i += 1 + n
    end = i + 5  # el 0 final, el tipo y la clase
    if end > len(q):
        return None
    name = b".".join(labels).lower()
    qtype = struct.unpack(">H", q[i + 1:i + 3])[0]
    head = q[:2]
    if name in DNS_NAMES and qtype == 1:
        return (head + b"\x81\x80" + struct.pack(">HHHH", 1, 1, 0, 0)
                + q[12:end] + b"\xc0\x0c" + struct.pack(">HHIH", 1, 1, 60, 4)
                + DNS_NAMES[name])
    return head + b"\x81\x83" + struct.pack(">HHHH", 1, 0, 0, 0) + q[12:end]


def dns_server():
    """Un servidor DNS en 127.0.0.1:53, o `None` si no se puede escuchar
    ahí."""
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        s.bind(("127.0.0.1", 53))
    except OSError as e:
        print(f"AVISO [consola]: sin DNS de prueba ({e}); "
              "sudo sysctl -w net.ipv4.ip_unprivileged_port_start=53")
        s.close()
        return None
    asked = []

    def serve():
        while True:
            q, peer = s.recvfrom(512)
            asked.append(q)
            r = dns_answer(q)
            if r:
                s.sendto(r, peer)

    threading.Thread(target=serve, daemon=True).start()
    return asked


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
    dns_asked = dns_server()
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
        type_(f"tcp 10.0.2.2 {port} hola red\r".encode())
        expect(b"conectado")
        got = expect(b"nsos> ")
        if b"eco: hola red\n" + b"." * 600 + b"fin" not in got.replace(b"\r", b""):
            raise SystemExit(f"FALLO [consola]: tcp: {got!r}")
        # Los nombres válidos se preguntan; los inválidos, no.
        type_(b"dns -mal 10.0.2.2\r")
        expect("no pude resolver \"-mal\" (código 5)".encode())
        expect(b"nsos> ")
        if dns_asked is not None:
            type_(b"dns nsos.prueba 10.0.2.2\r")
            expect(b"nsos.prueba: 10.0.2.2")
            expect(b"nsos> ")
            type_(b"dns NSOS.Prueba. 10.0.2.2\r")
            expect(b"NSOS.Prueba.: 10.0.2.2")
            expect(b"nsos> ")
            type_(b"dns no-existe.prueba 10.0.2.2\r")
            expect('no encontré "no-existe.prueba"'.encode())
            expect(b"nsos> ")
        # `tcp` por nombre, con el servidor de la configuración (el DNS de
        # QEMU, que le pregunta al del host): `.invalid` no existe nunca
        # (RFC 6761), y si el host no tiene DNS, la consulta vence a los
        # 10 s. En los dos casos, no hay conexión.
        type_(b"tcp no-existe.invalid 7 hola\r")
        expect('no encontré "no-existe.invalid"'.encode())
        expect(b"nsos> ")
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
    if "red: DHCP: 10.0.2.15/24, puerta de enlace 10.0.2.2" not in text:
        raise SystemExit("FALLO [consola]: red no tomó la dirección por DHCP")
    if dns_asked is not None and len(dns_asked) < 3:
        raise SystemExit(f"FALLO [consola]: el DNS recibió {len(dns_asked)} consultas")
    if served != [b"hola red\n"]:
        raise SystemExit(f"FALLO [consola]: el servidor recibió {served!r}")
    if status != 33:
        raise SystemExit(f"FALLO [consola]: QEMU salió con {status} (se esperaba 33)")
    print(f"OK [consola ({ARCH})]")
    return 0


if __name__ == "__main__":
    sys.exit(main())
