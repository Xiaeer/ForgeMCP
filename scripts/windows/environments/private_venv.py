"""Embedded in python-pip.ps1. Runs only inside a write Shell's MXC."""

import hashlib
import msvcrt
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import time
import venv


def plain(path):
    return not path.lstat().st_file_attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT


def usable(folder, base):
    # Writable state is a cache, never a source of interpreter permissions.
    config = folder / "pyvenv.cfg"
    scripts = folder / "Scripts"
    exe = scripts / "python.exe"
    try:
        if not all(map(plain, (folder, config, scripts, exe))):
            return False
        with config.open(encoding="utf-8") as stream:
            data = stream.read(8193)
        if len(data) > 8192:
            return False
        fields = dict(line.split(" = ", 1) for line in data.splitlines() if " = " in line)
        if (Path(fields.get("home", "")) != base
                or fields.get("include-system-site-packages") != "false"):
            return False
        # Reserve a distinct completion code. An early exit with status zero
        # (e.g. from a .pth file) is not a probe. Ignore startup output.
        probe = """
import sys, site, pip
from pathlib import Path
env = Path(sys.argv[1])
ok = (Path(sys.executable) == env / 'Scripts' / 'python.exe'
      and Path(sys.prefix) == env and Path(sys.base_prefix) == Path(sys.argv[2])
      and sys.version == sys.argv[3] and not site.ENABLE_USER_SITE
      and env / 'Lib' / 'site-packages' in Path(pip.__file__).parents)
sys.exit(73 if ok else 1)
"""
        result = subprocess.run(
            [exe, "-I", "-B", "-c", probe, folder, base, sys.version],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        return result.returncode == 73
    except (OSError, UnicodeError):
        return False


def prepare(base, relative):
    if (sys.implementation.name != "cpython" or Path(sys.executable) != base / "python.exe"
            or Path(sys.prefix) != base or sys.prefix != sys.base_prefix):
        sys.exit("The selected executable is not a standalone CPython installation.")
    # The helper already checked the relative cwd. Never join it to storage.
    identity = "\0".join((os.path.normcase(relative), os.path.normcase(base), sys.version))
    key = hashlib.sha256(identity.encode()).hexdigest()[:24]
    root = Path(os.environ["FORGEMCP_TOOL_HOME"]) / "python"
    root.mkdir(exist_ok=True)
    if not plain(root):
        sys.exit("Invalid private Python directory.")
    current = root / (key + ".current")
    lock = root / (key + ".lock")
    if any(p.exists() and not plain(p) for p in (lock, current)):
        sys.exit("Invalid private Python state.")
    with lock.open("a+b") as mutex:
        # The kernel releases the byte-range lock even on timeout or cancellation.
        mutex.seek(0)
        deadline = time.monotonic() + 60
        while True:
            try:
                msvcrt.locking(mutex.fileno(), msvcrt.LK_NBLCK, 1)
                break
            except PermissionError:
                if time.monotonic() >= deadline:
                    sys.exit("Timed out waiting for private Python setup.")
                time.sleep(0.1)

        if current.is_file():
            with current.open("rb") as stream:
                token = stream.read(9)
            if re.fullmatch(b"[0-9a-f]{8}", token):
                folder = root / (key + "-" + token.decode("ascii"))
                if usable(folder, base):
                    return folder.name

        # venv launchers contain absolute paths. Build at a new final location,
        # then atomically publish only its short token after the probe succeeds.
        token = os.urandom(4).hex()
        folder = root / (key + "-" + token)
        folder.mkdir()
        venv.EnvBuilder(with_pip=True).create(folder)
        if not usable(folder, base):
            sys.exit("Private Python interpreter or pip self-check failed.")
        pending = folder / ".pending"
        with pending.open("x", encoding="ascii") as stream:
            stream.write(token)
        os.replace(pending, current)
        return folder.name


if __name__ == "__main__":
    os.chdir(os.environ["HOME"])
    try:
        print(prepare(Path(sys.argv[1]), sys.argv[2]))
    except subprocess.CalledProcessError as error:
        sys.exit(f"Private Python ensurepip failed (exit {error.returncode}).")
    except OSError as error:
        sys.exit(f"Private Python filesystem operation failed (error {error.errno}).")
