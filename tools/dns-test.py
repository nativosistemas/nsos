#!/usr/bin/env python3
"""Prueba de DHCP y DNS (cell `red`, docs/red.md) desde la consola.

Dos arranques de nsos en QEMU con la red de usuario en 10.0.5.0/24 (no la
de siempre: así una dirección fija vieja no pasa por DHCP):

1. Por DHCP, con `dns=10.0.5.2` en la línea de comandos: el servidor de
   nombres es uno de prueba en el host (para nsos, 10.0.5.2:53; acá,
   127.0.0.1:53). `red` muestra la dirección que dio DHCP (10.0.5.20) y el
   servidor fijo; `dns` resuelve `servidor.prueba` y no encuentra
   `no.existe`; algo que no es un nombre ni una dirección no sale a la red;
   `tcp servidor.prueba <puerto>` llega a un servidor de eco del host.
2. Con `ip=10.0.5.30/24,10.0.5.2` y sin servidor de nombres: `red` muestra
   la dirección fija, no se pide DHCP, `dns` dice que no hay servidor y
   `tcp` a la dirección en números anda.

Escuchar en el puerto 53 pide root o
`sysctl -w net.ipv4.ip_unprivileged_port_start=53` (la CI lo hace).

    tools/dns-test.py            # x86_64
    ARCH=aarch64 tools/dns-test.py
"""

import os
import socket
import subprocess
import sys
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ARCH = os.environ.get("ARCH", "x86_64")
TIMEOUT = int(os.environ.get("TIMEOUT", "180"))
HOST = "10.0.5.2"
NET = "user,id=n0,net=10.0.5.0/24,host=10.0.5.2,dns=10.0.5.3,dhcpstart=10.0.5.20"


class DnsServer:
    """Contesta `servidor.prueba` → 10.0.5.2; lo demás no existe."""

    def __init__(self):
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        try:
            self.sock.bind(("127.0.0.1", 53))
        except PermissionError:
            raise SystemExit(
                "FALLO [dns]: no puedo escuchar en 127.0.0.1:53; hace falta root o "
                "`sudo sysctl -w net.ipv4.ip_unprivileged_port_start=53`")
        self.questions = []
        threading.Thread(target=self.serve, daemon=True).start()

    def serve(self):
        while True:
            try:
                q, addr = self.sock.recvfrom(512)
            except OSError:
                return
            if len(q) < 17:
                continue
            i, labels = 12, []
            while i < len(q) and q[i] != 0:
                n = q[i]
                labels.append(q[i + 1:i + 1 + n].decode(errors="replace"))
                i += 1 + n
            qend = i + 5
            name = ".".join(labels)
            self.questions.append(name)
            found = name == "servidor.prueba"
            r = q[:2] + (b"\x81\x80" if found else b"\x81\x83")
            r += bytes([0, 1, 0, int(found), 0, 0, 0, 0]) + q[12:qend]
            if found:
                r += bytes([0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]) + bytes([10, 0, 5, 2])
            self.sock.sendto(r, addr)

    def close(self):
        self.sock.close()


def echo_server():
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", 0))
    srv.listen(4)

    def serve():
        while True:
            try:
                conn, _ = srv.accept()
            except OSError:
                return
            with conn:
                data = b""
                while b"\n" not in data:
                    chunk = conn.recv(256)
                    if not chunk:
                        break
                    data += chunk
                conn.sendall(b"eco: " + data)

    threading.Thread(target=serve, daemon=True).start()
    return srv


def boot(extra_cmdline):
    if ARCH == "aarch64":
        img = os.path.join(ROOT, "build", "nsos-aarch64-dns.img")
        cmdline = "test-consola semihosting " + extra_cmdline
    else:
        img = os.path.join(ROOT, "build", "nsos-dns.iso")
        cmdline = "test-consola " + extra_cmdline
    env = dict(os.environ, ARCH=ARCH, CMDLINE=cmdline, ISO=img)
    subprocess.run(
        [os.path.join(ROOT, "tools", "build-image.sh"), "debug"],
        env=env, check=True, stdout=subprocess.DEVNULL,
    )
    return Console(subprocess.Popen(
        [os.path.join(ROOT, "tools", "run-qemu.sh"),
         "-netdev", NET, "-device", "virtio-net-pci,netdev=n0,romfile="]
        + os.environ.get("QEMU_EXTRA", "").split(),
        env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    ))


class Console:
    def __init__(self, q):
        self.q = q
        self.out = bytearray()
        self.lock = threading.Lock()
        self.seen = 0
        self.deadline = time.time() + TIMEOUT
        threading.Thread(target=self.reader, daemon=True).start()

    def reader(self):
        while True:
            b = self.q.stdout.read1(4096)
            if not b:
                return
            with self.lock:
                self.out.extend(b)

    def fail(self, msg):
        sys.stdout.write(self.out.decode(errors="replace"))
        if self.q.poll() is None:
            self.q.kill()
        raise SystemExit(f"FALLO [dns]: {msg}")

    def expect(self, text) -> str:
        if isinstance(text, str):
            text = text.encode()
        while time.time() < self.deadline:
            with self.lock:
                i = self.out.find(text, self.seen)
                if i >= 0:
                    got = bytes(self.out[self.seen:i + len(text)])
                    self.seen = i + len(text)
                    return got.decode(errors="replace").replace("\r", "")
            if self.q.poll() is not None:
                break
            time.sleep(0.05)
        self.fail(f"no apareció {text!r}")

    def command(self, line) -> str:
        """Teclea una línea y devuelve lo que salió hasta el próximo prompt."""
        for c in (line + "\r").encode():
            self.q.stdin.write(bytes([c]))
            self.q.stdin.flush()
            time.sleep(0.03)
        return self.expect(b"nsos> ")

    def finish(self):
        self.command_no_prompt("salir")
        self.expect("chau")
        try:
            status = self.q.wait(timeout=max(1, self.deadline - time.time()))
        except subprocess.TimeoutExpired:
            self.fail("QEMU no terminó")
        text = self.out.decode(errors="replace")
        sys.stdout.write(text)
        if status != 33:
            raise SystemExit(f"FALLO [dns]: QEMU salió con {status} (se esperaba 33)")
        return text

    def command_no_prompt(self, line):
        for c in (line + "\r").encode():
            self.q.stdin.write(bytes([c]))
            self.q.stdin.flush()
            time.sleep(0.03)


def check(con, got, *want):
    for w in want:
        if w not in got:
            con.fail(f"se esperaba {w!r} en {got!r}")


def main() -> int:
    dns = DnsServer()
    echo = echo_server()
    port = echo.getsockname()[1]
    try:
        # 1. DHCP, con el servidor de nombres de prueba.
        con = boot(f"dns={HOST}")
        con.expect(b"nsos> ")
        got = con.command("red")
        # DHCP puede tardar un momento: se vuelve a preguntar.
        for _ in range(20):
            if "todavía ninguna" not in got:
                break
            time.sleep(0.5)
            got = con.command("red")
        check(con, got, "dirección: 10.0.5.20/24 (DHCP)",
              "puerta de enlace: 10.0.5.2\n", "servidor de nombres: 10.0.5.2 (fija)")
        check(con, con.command("dns servidor.prueba"), "servidor.prueba: 10.0.5.2\n")
        check(con, con.command("dns no.existe"), 'no encontré "no.existe"')
        check(con, con.command("dns 10.0.5.999"),
              'no es un nombre ni una dirección "10.0.5.999"')
        check(con, con.command(f"tcp servidor.prueba {port} hola nombres"),
              "conectado", "eco: hola nombres")
        check(con, con.command(f"ssh pablo@no.existe {port}"), 'no encontré "no.existe"')
        text = con.finish()
        if "red: 10.0.5.20/24" not in text or "(dirección por DHCP)" not in text:
            raise SystemExit("FALLO [dns]: `red` no avisó la dirección de DHCP")
        want = ["servidor.prueba", "no.existe", "servidor.prueba", "no.existe"]
        if dns.questions != want:
            raise SystemExit(f"FALLO [dns]: el servidor de nombres recibió {dns.questions!r}")

        # 2. Dirección fija, sin servidor de nombres.
        dns.questions.clear()
        con = boot(f"ip=10.0.5.30/24,{HOST}")
        con.expect(b"nsos> ")
        check(con, con.command("red"), "dirección: 10.0.5.30/24 (fija)",
              "puerta de enlace: 10.0.5.2\n", "servidor de nombres: ninguno")
        check(con, con.command("dns servidor.prueba"),
              'no hay servidor de nombres "servidor.prueba"')
        check(con, con.command(f"tcp {HOST} {port} hola fija"),
              "conectado", "eco: hola fija")
        text = con.finish()
        if "DHCP" in text:
            raise SystemExit("FALLO [dns]: con dirección fija apareció DHCP")
        if dns.questions:
            raise SystemExit(f"FALLO [dns]: sin servidor de nombres se preguntó {dns.questions!r}")
    finally:
        dns.close()
        echo.close()
    print(f"OK [dns ({ARCH})]")
    return 0


if __name__ == "__main__":
    sys.exit(main())
