"""The Galaxy S4's screen over its console: sends Ctrl+S to the firmware
(bsp/exynos5410's keys), reads the BMP it prints in base64 between
`SCREEN <bytes>` and `END`, and writes it (a .png if Pillow is there and
the name ends in .png).

    python tools/screen5410.py --port COM8 shot.png
"""

import argparse
import base64
import sys
import time

import serial


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--port", required=True)
    ap.add_argument("--timeout", type=float, default=60, help="seconds to wait for END")
    ap.add_argument("out")
    args = ap.parse_args()
    port = serial.Serial(args.port, 115200, timeout=0.2)
    port.reset_input_buffer()
    port.write(b"\x13")
    lines, size, inside = [], None, False
    buf = b""
    end = time.time() + args.timeout
    while time.time() < end:
        buf += port.read(4096)
        *done, buf = buf.split(b"\n")
        for raw in done:
            line = raw.strip().decode("ascii", "replace")
            if line.startswith("SCREEN "):
                size, inside, lines = int(line.split()[1]), True, []
            elif line == "END" and inside:
                data = base64.b64decode("".join(lines))
                if len(data) != size:
                    sys.exit(f"got {len(data)} bytes, not {size}")
                write(args.out, data)
                return
            elif inside:
                lines.append(line)
    sys.exit("no screen in time" if size is None else "the screen was cut short")


def write(name, bmp):
    if name.lower().endswith(".png"):
        import io

        from PIL import Image

        Image.open(io.BytesIO(bmp)).save(name)
    else:
        with open(name, "wb") as f:
            f.write(bmp)
    print(f"{name}: {len(bmp)} bytes of BMP")


if __name__ == "__main__":
    main()
