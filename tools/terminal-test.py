#!/usr/bin/env python3
"""Prueba de la consola interactiva (cell `consola`, docs/consola.md).

Arranca nsos en QEMU con `test-consola`, espera el prompt y teclea
comandos por el puerto serie, de a un byte (como una persona: la FIFO del
UART es chica y el kernel la mira cada 10 ms). Comprueba las respuestas,
que la edición funcione, que la salida de la consola no lleve el prefijo
`[consola]` y que nsos termine bien después de `salir`.

    tools/terminal-test.py            # x86_64
    ARCH=aarch64 tools/terminal-test.py
"""

import os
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
    q = subprocess.Popen(
        [os.path.join(ROOT, "tools", "run-qemu.sh")],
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
    if status != 33:
        raise SystemExit(f"FALLO [consola]: QEMU salió con {status} (se esperaba 33)")
    print(f"OK [consola ({ARCH})]")
    return 0


if __name__ == "__main__":
    sys.exit(main())
