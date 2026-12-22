#!/usr/bin/env python3
"""Guarded over-the-network update of the C220 /home partition.

One deployment is a sequence of steps against one private work directory, each
run separately so a person decides between them:

    init     create the work directory: credentials, pinned certificate, expected
             hashes of what is on the camera now
    backup   fresh full /home, NVRAM and owner backups, verified off-device
    build    the new /home image from the backed-up one, changing only the
             firmware (and the engine, with --engine)
    stage    upload the image and worker and run every guard; nothing is stopped
    flash    run the worker once, then compare the readback byte for byte
    reboot   one reboot, only after a verified readback
    verify   post-reboot flash, binaries, owner files, health, and close the shell
    status   read-only camera checks; reconcile a changed boot locally if possible

Every step refuses to continue on any mismatch, and none of them retries a
write or a reboot. On a failure after `flash` has started: do not reboot and do
not relaunch; use the recovery plan in docs/setup-and-recovery.md.

The maintenance shell is opened through the authenticated API
(`POST /maintenance/enable`) or a card's maintenance.txt before `backup`.
The work directory holds raw flash and owner secrets: keep it private.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import re
import shlex
import shutil
import socket
import ssl
import subprocess
import sys
import tarfile
import time
from contextlib import contextmanager
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
TARGET = "armv7-unknown-linux-musleabihf"
WORKER = REPO / "native/c220-home-update.sh"
HOME_BYTES = 4_915_200
NVRAM_BYTES = 1_441_792
BLOCK = 65_536
SAFE_TOKEN = re.compile(r"[a-zA-Z0-9/_.-]+")
MD5 = re.compile(r"[0-9a-f]{32}")


class StepFailed(RuntimeError):
    pass


def require(condition: object, message: str) -> None:
    if not condition:
        raise StepFailed(message)


def md5(data: bytes) -> str:
    return hashlib.md5(data).hexdigest()


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def read_json(path: Path) -> dict:
    return json.loads(path.read_text())


def write_json(path: Path, value: object) -> None:
    path.write_text(json.dumps(value, indent=2) + "\n")


# --- camera shell ----------------------------------------------------------

IAC, DONT, DO, WONT, WILL, SB, SE = 255, 254, 253, 252, 251, 250, 240


class Shell:
    """The camera's telnet root shell, driven with markers the echo cannot fake."""

    def __init__(self, host: str, port: int = 23, timeout: float = 5.0, *, readonly=False):
        self.socket = socket.create_connection((host, port), timeout=timeout)
        try:
            self._login()
            if not readonly:
                self.run("stty -echo 2>/dev/null; true", timeout=5)
        except BaseException:
            self.close()
            raise

    def _login(self) -> None:
        self.socket.settimeout(0.4)
        banner = self._read_until((b"login:", b"# ", b"$ "), time.time() + 8)
        if b"login:" in banner:
            password = os.environ.get("C220_SHELL_PASSWORD")
            require(password, "the shell asks for a login; set C220_SHELL_PASSWORD")
            self.socket.sendall(os.environ.get("C220_SHELL_USER", "root").encode() + b"\n")
            self._read_until((b"Password:",), time.time() + 8)
            self.socket.sendall(password.encode() + b"\n")
            after = self._read_until((b"# ", b"$ ", b"incorrect"), time.time() + 10)
            require(b"incorrect" not in after and (b"# " in after or b"$ " in after),
                    "the camera rejected the shell login")

    def reboot_once(self) -> None:
        # Wait for the command's real exit status, then for the peer to close.
        # Closing immediately after sendall can HUP the shell before it runs.
        self.run("sync && reboot", timeout=15)
        require(self.wait_closed(30), "old shell session did not close after reboot acknowledgement")

    def wait_closed(self, timeout: float) -> bool:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            try:
                if not self.socket.recv(4096):
                    return True
            except socket.timeout:
                continue
            except ConnectionResetError:
                return True
        return False

    def _strip_telnet(self, data: bytes) -> bytes:
        """Refuse every option the server offers and drop negotiation bytes."""
        out = bytearray()
        index = 0
        while index < len(data):
            byte = data[index]
            if byte != IAC or index + 1 >= len(data):
                out.append(byte)
                index += 1
                continue
            command = data[index + 1]
            if command in (DO, DONT, WILL, WONT) and index + 2 < len(data):
                option = data[index + 2]
                if command == DO:
                    self.socket.sendall(bytes([IAC, WONT, option]))
                elif command == WILL:
                    self.socket.sendall(bytes([IAC, DONT, option]))
                index += 3
            elif command == SB:
                end = data.find(bytes([IAC, SE]), index + 2)
                index = len(data) if end < 0 else end + 2
            elif command == IAC:
                out.append(IAC)
                index += 2
            else:
                index += 2
        return bytes(out)

    def _read_until(self, needles: tuple[bytes, ...], deadline: float) -> bytes:
        collected = b""
        while time.time() < deadline:
            try:
                chunk = self.socket.recv(65536)
            except socket.timeout:
                continue
            require(chunk, "maintenance shell disconnected")
            collected += self._strip_telnet(chunk)
            if any(needle in collected for needle in needles):
                break
        return collected

    def run(self, command: str, timeout: float = 180) -> str:
        """Run `command`; its output, or StepFailed unless it exited 0."""
        nonce = f"{time.time_ns() % 10**9}"
        # `$((0))` makes the printed markers differ from the command's own text.
        # One line, so no prompt is printed between the command and its status.
        line = (f"echo C220_BEGIN{nonce}$((0)); {command}; "
                f"echo C220_STATUS{nonce}$((0)):$?:END\n")
        self.socket.sendall(line.encode())
        done = re.compile(rf"C220_STATUS{nonce}0:(\d+):END".encode())
        raw = b""
        deadline = time.time() + timeout
        while not done.search(raw):
            require(time.time() < deadline, "shell timed out: " + command.split(";")[0])
            raw += self._read_until((b":END",), deadline)
        text = raw.replace(b"\r", b"").decode(errors="replace")
        begin = f"C220_BEGIN{nonce}0\n"
        require(begin in text, "shell output lost its start marker")
        body, status = text.split(begin, 1)[1].split(f"C220_STATUS{nonce}0:", 1)
        code = status.split(":", 1)[0]
        require(code == "0", f"shell command failed ({code}): " + command.split(";")[0])
        return body.strip()

    def read_binary(self, path: str) -> bytes:
        text = self.run("uuencode -m " + shlex.quote(path) + " payload")
        lines = [line.strip() for line in text.splitlines()]
        payload = "".join(line for line in lines
                          if line != "====" and re.fullmatch(r"[A-Za-z0-9+/=]+", line))
        return base64.b64decode(payload, validate=True)

    def upload(self, data: bytes, path: str) -> None:
        require(path.startswith("/tmp/c220-update-") and SAFE_TOKEN.fullmatch(path),
                "refusing an upload outside the private /tmp directory")
        encoded = b"begin-base64 600 payload\n" + base64.encodebytes(data) + b"====\n"
        self.socket.sendall(
            (f"stty -icanon min 1 time 0; echo C220_UPLOAD_$((0))READY; "
             f"head -c {len(encoded)} | uudecode -o {path}; status=$?; stty icanon; "
             f"md5sum {path}; echo C220_UPLOAD_DONE$((0)):$status\n").encode())
        require(b"C220_UPLOAD_0READY" in self._read_until((b"C220_UPLOAD_0READY",), time.time() + 15),
                "camera did not accept the upload")
        for index in range(0, len(encoded), 32768):
            self.socket.sendall(encoded[index:index + 32768])
        result = self._read_until((b"C220_UPLOAD_DONE0:",), time.time() + 120)
        if b"\n" not in result.split(b"C220_UPLOAD_DONE0:")[-1]:
            result += self._read_until((b"\n",), time.time() + 5)
        text = result.decode(errors="replace")
        require("C220_UPLOAD_DONE0:0" in text and md5(data) in text,
                "upload incomplete or corrupted: " + path)

    def close(self) -> None:
        self.socket.close()


# --- the work directory ----------------------------------------------------

class Work:
    def __init__(self, root: Path, camera: str | None):
        self.root = root
        # The basename becomes part of the camera's shell commands.
        require(re.fullmatch(r"[a-zA-Z0-9_.-]+", root.name), "unsafe work directory name")
        require((root / "update.json").is_file(), f"{root} is not an initialised work directory")
        self.config = read_json(root / "update.json")
        self.camera = camera or self.config.get("camera")
        require(self.camera, "pass --camera or set C220_CAMERA_IP")
        self.cert = root / "camera-current-cert.pem"
        der = subprocess.run(["openssl", "x509", "-in", str(self.cert), "-outform", "DER"],
                             capture_output=True, check=True).stdout
        require(sha256(der) == self.config["cert_sha256"],
                "camera certificate does not match the pinned SHA-256")
        auth = {}
        for line in (root / "credentials/standalone_auth.conf").read_text().splitlines():
            if "=" in line and not line.lstrip().startswith("#"):
                key, value = line.split("=", 1)
                words = shlex.split(value.strip())
                if words:
                    auth[key.strip()] = words[0]
        self.http_user = auth["STANDALONE_HTTP_USERNAME"]
        port = auth.get("STANDALONE_RTSPS_PORT") or "322"
        require(re.fullmatch(r"[0-9]{1,5}", port) and 0 < int(port) <= 65535
                and int(port) not in (23, 8080), "invalid RTSPS port")
        self.rtsps_port = int(port)
        names = [value for kind, value in
                 ssl._ssl._test_decode_cert(str(self.cert)).get("subjectAltName", [])
                 if kind == "DNS" and value not in ("localhost", "localhost.localdomain")]
        self.host = names[0] if names else self.camera

    def path(self, name: str) -> Path:
        return self.root / name

    def json(self, name: str) -> dict:
        return read_json(self.root / name)

    @property
    def remote(self) -> str:
        return "/tmp/c220-update-" + self.root.name

    def shell(self, *, readonly=False) -> Shell:
        return Shell(self.camera, readonly=readonly)

    def request(self, endpoint: str, method: str = "GET") -> str:
        password = (self.root / "credentials/standalone_http_password").read_text().rstrip("\r\n")
        auth = (self.http_user + ":" + password).replace("\\", "\\\\").replace('"', '\\"')
        require("\n" not in auth and "\r" not in auth, "credential contains a newline")
        result = subprocess.run(
            ["curl", "--disable", "--silent", "--show-error", "--digest", "--config", "-",
             "--cacert", str(self.cert), "--resolve", f"{self.host}:8080:{self.camera}",
             "--noproxy", "*", "--connect-timeout", "5", "--max-time", "25", "-X", method,
             "--write-out", "\n%{http_code}", f"https://{self.host}:8080/{endpoint}"],
            input=f'user = "{auth}"\n', text=True, capture_output=True)
        require(result.returncode == 0, "verified TLS request failed: " + result.stderr.strip())
        body, code = result.stdout.rsplit("\n", 1)
        require(code in ("200", "202"), f"HTTP {code} for {endpoint}")
        return body


# --- steps -----------------------------------------------------------------

def step_init(args) -> None:
    root = args.work
    require(not root.exists(), f"{root} already exists; every deployment gets a new directory")
    for name in ("home_md5", "firmware_md5", "engine_md5"):
        value = getattr(args, name)
        require(value and MD5.fullmatch(value), f"--{name.replace('_', '-')} needs an MD5")
    require(re.fullmatch(r"[0-9a-f]{64}", args.cert_sha256 or ""), "--cert-sha256 needs a SHA-256")
    old = os.umask(0o077)
    try:
        root.mkdir(parents=True)
        # copyfile, not copy2: the private umask decides the modes, not the source's.
        shutil.copytree(args.credentials, root / "credentials", copy_function=shutil.copyfile)
        (root / "credentials").chmod(0o700)
        shutil.copyfile(args.cert, root / "camera-current-cert.pem")
    finally:
        os.umask(old)
    write_json(root / "update.json", {
        "camera": args.camera, "cert_sha256": args.cert_sha256,
        "expected": {"home_md5": args.home_md5, "firmware_md5": args.firmware_md5,
                     "engine_md5": args.engine_md5}})
    Work(root, args.camera)  # proves the pin and the credentials before anything else
    print(f"PASS: {root} initialised; certificate matches the pin.")


def step_backup(work: Work) -> None:
    expected = work.config["expected"]
    for name in ("mtd6-home-before.bin", "mtd7-nvram-before.private.bin", "backup.json"):
        require(not work.path(name).exists(), "backup already started; use a fresh work directory")
    q = work.shell()
    try:
        boot = q.run("cat /proc/sys/kernel/random/boot_id")
        require(re.fullmatch(r"[0-9a-f-]{36}", boot), "unreadable boot id")
        layout = q.run("cat /proc/mtd; readlink -f /dev/block/by-name/home; cat /proc/mounts")
        require('mtd6: 004b0000 00010000 "home"' in layout and "/dev/mtdblock6" in layout,
                "unexpected home partition layout")
        require('mtd7: 00160000 00010000 "nvram"' in layout and " /home/nvram " in layout,
                "unexpected NVRAM partition layout")
        for path, want in (("/home/c220-firmware", expected["firmware_md5"]),
                           ("/home/c220-media-engine", expected["engine_md5"])):
            require(want in q.run("md5sum " + path), f"{path} is not the expected build")
        require(expected["home_md5"] in q.run("md5sum /dev/mtd6"),
                "/home flash is not the expected image")
        home = q.read_binary("/dev/mtd6")
        require(len(home) == HOME_BYTES and md5(home) == expected["home_md5"],
                "/home backup did not transfer intact")
        work.path("mtd6-home-before.bin").write_bytes(home)
        nvram = q.read_binary("/dev/mtd7")
        require(len(nvram) == NVRAM_BYTES and md5(nvram) in q.run("md5sum /dev/mtd7"),
                "NVRAM backup did not transfer intact")
        work.path("mtd7-nvram-before.private.bin").write_bytes(nvram)
        remote = work.remote
        q.run(f"mkdir {remote} && chmod 700 {remote}")
        q.run(f"tar -cf {remote}/owner-before.tar -C /home/nvram .")
        owner = q.read_binary(f"{remote}/owner-before.tar")
        require(md5(owner) in q.run(f"md5sum {remote}/owner-before.tar"),
                "owner backup did not transfer intact")
        work.path("owner-before.private.tar").write_bytes(owner)
        q.run(f"rm {remote}/owner-before.tar")
        protected = q.run("md5sum " + " ".join(f"/dev/mtd{n}" for n in (0, 1, 2, 3, 4, 5, 8, 9)))
        work.path("protected.before.md5").write_text(protected + "\n")
        checks = []
        with tarfile.open(work.path("owner-before.private.tar")) as archive:
            for member in archive.getmembers():
                name = member.name.removeprefix("./")
                if not member.isfile():
                    continue
                # Stable owner configuration and identity only; logs and the
                # remembered time change on their own.
                if ((name.startswith("system/") and name != "system/.last_known_time")
                        or name == "fs_config/wpa_supplicant.conf"
                        or name.startswith("config/eufy_wifi")):
                    require(not any(c in name for c in "\n\r") and ".." not in name.split("/"),
                            "unsafe owner file name")
                    checks.append(md5(archive.extractfile(member).read()) + "  /home/nvram/" + name)
        require(checks, "no owner files to guard")
        work.path("owner-before-checks.md5").write_text("\n".join(checks) + "\n")
        require(q.run("cat /proc/sys/kernel/random/boot_id") == boot, "camera rebooted during backup")
        write_json(work.path("backup.json"), {
            "boot": boot, "remote": remote, "home_md5": md5(home), "home_sha256": sha256(home),
            "nvram_sha256": sha256(nvram), "old_firmware_md5": expected["firmware_md5"],
            "old_engine_md5": expected["engine_md5"]})
        print("PASS: full /home, NVRAM and owner backups verified off-device; "
              "flash and binaries match the expected deployment.")
    finally:
        q.close()


def manifest(tree: Path) -> dict:
    result = {}
    for path in tree.rglob("*"):
        name = str(path.relative_to(tree))
        if path.is_symlink():
            result[name] = ["link", os.readlink(path)]
        elif path.is_file():
            result[name] = ["file", sha256(path.read_bytes()), path.stat().st_mode & 0o777]
    return result


def unsquash(image: Path, into: Path) -> None:
    subprocess.run(["unsquashfs", "-no-progress", "-no-xattrs", "-d", str(into), str(image)],
                   check=True, stdout=subprocess.DEVNULL, preexec_fn=lambda: os.umask(0))


def checked_backup(work: Work) -> dict:
    backup = work.json("backup.json")
    require(backup["remote"] == work.remote, "work directory no longer matches the backup")
    for name, size, key in (("mtd6-home-before.bin", HOME_BYTES, "home_sha256"),
                            ("mtd7-nvram-before.private.bin", NVRAM_BYTES, "nvram_sha256")):
        data = work.path(name).read_bytes()
        require(len(data) == size and sha256(data) == backup[key], f"{name} changed since backup")
    return backup


def step_build(work: Work, firmware: Path, engine: Path | None) -> None:
    checked_backup(work)
    base, stage, verify = work.path("base-home"), work.path("stage"), work.path("verify")
    for tree in (base, stage, verify):
        require(not tree.exists(), f"{tree} exists; build runs once per work directory")
    unsquash(work.path("mtd6-home-before.bin"), base)
    for forbidden in ("app/anker_t8w11", "app/priv.key", "app/ipclink_eufy", "c220-daemon"):
        require(not (base / forbidden).exists(), f"the live /home still contains {forbidden}")
    require((base / "nvram").is_dir() and not (base / "nvram").is_symlink()
            and not list((base / "nvram").iterdir()),
            "the image's nvram mount point is not empty")
    shutil.copytree(base, stage, symlinks=True)
    before = manifest(stage)
    replaced = [("c220-firmware", firmware)] + ([("c220-media-engine", engine)] if engine else [])
    for name, source in replaced:
        require((stage / name).is_file() and not (stage / name).is_symlink(),
                f"expected a regular /home/{name} in the backup")
        shutil.copyfile(source, stage / name)
        (stage / name).chmod(0o755)
    subprocess.run(["llvm-strip", "-s", str(stage / "c220-firmware")], check=True)
    for name, _ in replaced:
        check = subprocess.run([REPO / "native/check-camera-binary.sh", stage / name])
        require(check.returncode == 0, f"wrong camera binary: {name}")
    after = manifest(stage)
    delta = sorted(p for p in before.keys() | after.keys() if before.get(p) != after.get(p))
    require(delta == sorted(name for name, _ in replaced), f"unexpected image delta: {delta}")
    image = work.path("c220-home.squashfs")
    subprocess.run(["mksquashfs", str(stage), str(image), "-comp", "xz", "-b", "131072",
                    "-noappend", "-no-progress", "-all-root", "-quiet"], check=True)
    unsquash(image, verify)
    require(manifest(verify) == after, "the image does not unpack to the staged tree")
    require((verify / "nvram").is_dir() and not (verify / "nvram").is_symlink(),
            "the image lost its NVRAM mount point")
    size = image.stat().st_size
    aligned = (size + BLOCK - 1) // BLOCK * BLOCK
    require(aligned + BLOCK <= HOME_BYTES, "the image does not fit the partition")
    padded = image.read_bytes() + bytes(aligned - size)
    write = padded + bytes(BLOCK)  # the sacrificial block this board's writes drop
    work.path("readback.img").write_bytes(padded)
    work.path("write.img").write_bytes(write)
    source = subprocess.run(["git", "-C", str(REPO), "describe", "--always", "--dirty"],
                            capture_output=True, text=True, check=True).stdout.strip()
    proof = {"source": source, "image_bytes": size, "verify_blocks": aligned // BLOCK,
             "write_blocks": len(write) // BLOCK, "padded_md5": md5(padded),
             "padded_sha256": sha256(padded), "write_md5": md5(write), "write_sha256": sha256(write),
             "firmware_md5": md5((stage / "c220-firmware").read_bytes()),
             "firmware_sha256": sha256((stage / "c220-firmware").read_bytes()),
             "engine_md5": md5((stage / "c220-media-engine").read_bytes()), "delta": delta}
    write_json(work.path("deployment.json"), proof)
    print(json.dumps(proof, indent=2))


PROCESS_SCAN = r"""for directory in /proc/[0-9]*; do
command=$(tr '\000' ' ' <"$directory/cmdline" 2>/dev/null || true)
kind=
case "$command" in
/home/c220-firmware*) kind=firmware ;;
/home/c220-media-engine*) kind=engine ;;
*'/home/script/c220-startup.sh'*) kind=startup ;;
*'/home/script/c220-wifi.sh'*) kind=wifi ;;
*'/home/script/c220-button.sh'*) kind=button ;;
esac
if [ -n "$kind" ]; then printf '%s %s ' "$kind" "${directory##*/}"; awk '{print $22}' "$directory/stat"; fi
done"""


def checked_images(work: Work) -> dict:
    meta = work.json("deployment.json")
    write = work.path("write.img").read_bytes()
    padded = work.path("readback.img").read_bytes()
    require(sha256(write) == meta["write_sha256"] and md5(write) == meta["write_md5"],
            "write.img changed since build")
    require(sha256(padded) == meta["padded_sha256"] and md5(padded) == meta["padded_md5"],
            "readback.img changed since build")
    # The worker passes these counts to dd. A short write is a broken boot
    # image even if the complete upload passed every hash check.
    require(padded and len(padded) % BLOCK == 0 and len(write) <= HOME_BYTES
            and write == padded + bytes(BLOCK)
            and meta["write_blocks"] == len(write) // BLOCK
            and meta["verify_blocks"] == len(padded) // BLOCK,
            "inconsistent write or readback block counts")
    return meta


def require_unlaunched(work: Work) -> None:
    for name in ("flash-issued.json", "launch.log", "flash-verified.json", "reboot-issued.json"):
        require(not work.path(name).exists(), "flash already attempted; use status, never relaunch")


def issue_once(work: Work, name: str, boot: str) -> None:
    # Persist intent before sending, even if the network or host dies mid-command.
    with work.path(name).open("x") as receipt:
        json.dump({"old_boot": boot, "issued": True}, receipt)
        receipt.flush()
        os.fsync(receipt.fileno())
    directory = os.open(work.root, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)


def step_stage(work: Work) -> None:
    require_unlaunched(work)
    meta, backup = checked_images(work), checked_backup(work)
    remote = backup["remote"]
    q = work.shell()
    try:
        require(q.run("cat /proc/sys/kernel/random/boot_id") == backup["boot"],
                "camera rebooted since the backup; start a new work directory")
        rows = [line.split() for line in q.run(PROCESS_SCAN).splitlines()]
        require(all(len(r) == 3 and r[1].isdigit() and r[2].isdigit() for r in rows),
                "unreadable process table")
        for kind in ("firmware", "engine", "startup"):
            require(sum(r[0] == kind for r in rows) == 1, f"expected exactly one {kind} process")
        firmware_pid = next(r[1] for r in rows if r[0] == "firmware")
        helpers = [r[1] for r in rows if r[0] in ("startup", "wifi", "button")]
        work.path("processes.before").write_text("".join(f"{p} {s}\n" for _, p, s in rows))
        work.path("helpers.before").write_text("".join(p + "\n" for p in helpers))
        values = {"ROOT": remote, "BOOT": backup["boot"], "OLD_HOME_MD5": backup["home_md5"],
                  "OLD_FIRMWARE_MD5": backup["old_firmware_md5"],
                  "ENGINE_MD5": backup["old_engine_md5"], "WRITE_MD5": meta["write_md5"],
                  "READBACK_MD5": meta["padded_md5"],
                  "WRITE_BYTES": work.path("write.img").stat().st_size,
                  "VERIFY_BYTES": work.path("readback.img").stat().st_size,
                  "WRITE_BLOCKS": meta["write_blocks"], "VERIFY_BLOCKS": meta["verify_blocks"],
                  "FIRMWARE_PID": firmware_pid}
        # Every value is a generated number, a fixed hash or a private /tmp path.
        require(all(SAFE_TOKEN.fullmatch(str(v)) for v in values.values()), "unsafe guard value")
        body = WORKER.read_text().split("\n", 1)[1]
        worker = "#!/bin/sh\n" + "".join(f"{k}={v}\n" for k, v in values.items()) + body
        work.path("worker.sh").write_text(worker)
        subprocess.run(["sh", "-n", str(work.path("worker.sh"))], check=True)
        write_json(work.path("live.json"), {"boot": backup["boot"], "processes": rows, "remote": remote})
        for local, name in (("worker.sh", "worker.sh"), ("owner-before-checks.md5", "owner.before.md5"),
                            ("protected.before.md5", "protected.before.md5"),
                            ("helpers.before", "helpers.before"),
                            ("processes.before", "processes.before"), ("write.img", "write.img")):
            q.upload(work.path(local).read_bytes(), f"{remote}/{name}")
        result = q.run(f"sh -n {remote}/worker.sh && sh {remote}/worker.sh --preflight")
        work.path("stage-preflight.log").write_text(result + "\n")
        require("PREFLIGHT_PASSED" in result, "camera-side preflight failed")
        print("PASS: uploads, worker syntax and every guard on the camera; "
              "nothing stopped and no flash written.")
    finally:
        q.close()


def step_flash(work: Work) -> None:
    require_unlaunched(work)
    checked_images(work)
    backup = checked_backup(work)
    remote = backup["remote"]
    q = work.shell()
    try:
        require(q.run("cat /proc/sys/kernel/random/boot_id") == backup["boot"], "camera rebooted")
        require(q.run(f"cat {remote}/state") == "PREFLIGHT_PASSED", "stage has not passed")
        q.run(f"test ! -e {remote}/worker.lock")
        require(md5(work.path("worker.sh").read_bytes()) in q.run(f"md5sum {remote}/worker.sh"),
                "the staged worker changed")
        issue_once(work, "flash-issued.json", backup["boot"])
        result = q.run(f'(trap "" HUP; exec sh {remote}/worker.sh) </dev/null '
                       f'>{remote}/worker.log 2>&1 & echo WORKER_STARTED:$!')
        require("WORKER_STARTED:" in result, "worker did not start")
        work.path("launch.log").write_text(result + "\n")
        print("Guarded flash worker started once; the reboot is a separate step.", flush=True)
    finally:
        q.close()
    for _ in range(20):
        time.sleep(4)
        q = work.shell()
        try:
            require(q.run("cat /proc/sys/kernel/random/boot_id") == backup["boot"],
                    "unexpected reboot; never relaunch the worker")
            state = q.run(f"cat {remote}/state")
            if state == "FAILED_DO_NOT_REBOOT":
                work.path("flash-worker-failed.log").write_text(q.run(f"cat {remote}/worker.log"))
                raise StepFailed("worker stopped; DO NOT REBOOT or relaunch. Inspect the saved log.")
            if state != "READBACK_VERIFIED_DO_NOT_REBOOT_YET":
                print("flash state: " + state, flush=True)
                continue
            work.path("flash-worker.log").write_text(q.run(f"cat {remote}/worker.log") + "\n")
            actual = q.read_binary(f"{remote}/readback.img")
            require(actual == work.path("readback.img").read_bytes(),
                    "STOP: host byte comparison failed; do not reboot")
            full = q.read_binary("/dev/mtd6")
            old = work.path("mtd6-home-before.bin").read_bytes()
            require(full == actual + old[len(actual):],
                    "STOP: flash changed outside the image range; do not reboot")
            work.path("mtd6-home-after.bin").write_bytes(full)
            q.run(f"md5sum -c {remote}/owner.before.md5 >{remote}/owner.hostverified.log && "
                  f"md5sum -c {remote}/protected.before.md5 >{remote}/protected.hostverified.log")
            write_json(work.path("flash-verified.json"), {
                "byte_equal": True, "tail_preserved": True, "owner_protected_preserved": True,
                "home_md5": md5(full), "home_sha256": sha256(full)})
            print("PASS: readback byte-equal, partition tail unchanged, owner and protected "
                  "partitions unchanged. The single reboot may be requested.")
            return
        finally:
            q.close()
    raise StepFailed("worker timed out; do not reboot or relaunch; inspect its state")


BOOT_ID = re.compile(r"[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}")


def checked_flash(work: Work) -> tuple[dict, dict]:
    backup, verified = checked_backup(work), work.json("flash-verified.json")
    require(BOOT_ID.fullmatch(backup["boot"]) and verified["byte_equal"] is True
            and verified["tail_preserved"] is True and verified["owner_protected_preserved"] is True,
            "the flash was not verified")
    full = work.path("mtd6-home-after.bin").read_bytes()
    require(len(full) == HOME_BYTES and sha256(full) == verified["home_sha256"]
            and md5(full) == verified["home_md5"], "verified flash copy changed")
    return backup, verified


def check_receipt(work: Work, old: str) -> None:
    receipt = work.json("reboot-issued.json")
    require(receipt.get("issued") is True and receipt.get("old_boot") == old,
            "reboot receipt does not match backup")


def confirm_boot(work: Work, boot: str, old: str, health: dict) -> None:
    check_receipt(work, old)
    require(BOOT_ID.fullmatch(boot) and boot != old, "new boot not confirmed")
    require(health.get("ready") is True, "not ready")
    path = work.path("new-boot.txt")
    if path.exists():
        require(path.read_text().strip() == boot, "camera rebooted again")
    else:
        write_json(work.path("health-after.json"), health)
        with path.open("x") as record:
            record.write(boot + "\n")


def step_status(work: Work) -> None:
    """Never enable/disable maintenance, launch a worker or issue a reboot."""
    backup = checked_backup(work)
    old = backup["boot"]
    print("Local evidence:", ", ".join(name for name in (
        "flash-issued.json", "launch.log", "flash-verified.json", "reboot-issued.json",
        "reboot-acknowledged.json", "new-boot.txt") if work.path(name).exists()) or "backup only")
    if not port_open(work.camera, 23):
        health = json.loads(work.request("healthz"))
        print("Pinned HTTPS ready:", health.get("ready") is True)
        raise StepFailed("maintenance closed; cannot confirm boot ID. No changes made; do not retry")
    q = work.shell(readonly=True)
    try:
        boot = q.run("cat /proc/sys/kernel/random/boot_id")
        require(BOOT_ID.fullmatch(boot), "invalid boot ID")
        print("Current boot:", boot)
        if boot == old:
            state = q.run(f"cat {backup['remote']}/state")
            print("Worker state:", state)
            if state == "READBACK_VERIFIED_DO_NOT_REBOOT_YET":
                checked_images(work)
                image = work.path("readback.img").read_bytes()
                before = work.path("mtd6-home-before.bin").read_bytes()
                require(q.read_binary(f"{backup['remote']}/readback.img") == image
                        and q.read_binary("/dev/mtd6") == image + before[len(image):],
                        "readback mismatch; preserve recovery shell")
                print("Image and tail match. Diagnostic only; not a flash approval.")
            raise StepFailed("still on original boot; preserve recovery shell, do not relaunch or reboot")
        _, verified = checked_flash(work)
        require(verified["home_md5"] in q.run("md5sum /dev/mtd6"), "unexpected flash; preserve recovery")
        health = json.loads(work.request("healthz"))
        require(q.run("cat /proc/sys/kernel/random/boot_id") == boot, "boot changed during status")
        confirm_boot(work, boot, old, health)
        print("New boot confirmed locally. Run verify now to check acceptance and close maintenance.")
    finally:
        q.close()


def step_reboot(work: Work) -> None:
    require(not work.path("reboot-issued.json").exists() and not work.path("new-boot.txt").exists(),
            "reboot already attempted; use status, never retry")
    backup, verified = checked_flash(work)
    remote = backup["remote"]
    q = work.shell()
    try:
        require(q.run("cat /proc/sys/kernel/random/boot_id") == backup["boot"], "camera rebooted")
        require(verified["home_md5"] in q.run("md5sum /dev/mtd6"), "flash changed since verification")
        require(q.run(f"cat {remote}/state") == "READBACK_VERIFIED_DO_NOT_REBOOT_YET",
                "worker state is not verified")
        uptime = float(q.run("cat /proc/uptime").split()[0])
        require(uptime > 0, "invalid old uptime")
        issue_once(work, "reboot-issued.json", backup["boot"])
        q.run(f"mkdir {remote}/reboot.lock")
        started = time.monotonic()
        print("One reboot requested; it will not be retried. On uncertainty use status.", flush=True)
        q.reboot_once()
        write_json(work.path("reboot-acknowledged.json"), {
            "old_boot": backup["boot"], "acknowledged": True, "session_closed": True})
    finally:
        q.close()
    for _ in range(18):
        time.sleep(5)
        try:
            health = json.loads(work.request("healthz"))
            if health.get("ready") is not True:
                continue
            current = json.loads(work.request("status")).get("stream", {}).get("uptime_sec")
        except (StepFailed, ValueError) as error:
            print("waiting for the camera:", error, flush=True)
            continue
        # A ready response alone is not proof of a reboot. Before the sole POST,
        # require a fresh kernel uptime over pinned TLS and a closed old listener.
        require(type(current) is int and 0 < current < uptime
                and current <= time.monotonic() - started + 1, "no credible uptime reset; use status")
        require(not port_open(work.camera, 23), "maintenance already open; use status")
        with maintenance(work, enable=True) as q:
            confirm_boot(work, q.run("cat /proc/sys/kernel/random/boot_id"), backup["boot"], health)
        print("PASS: confirmed new boot with verified TLS. Run verify now to close maintenance.")
        return
    raise StepFailed("camera did not become ready in time; do not reflash or reboot again")


def port_open(host: str, port: int) -> bool:
    try:
        socket.create_connection((host, port), timeout=3).close()
        return True
    except ConnectionRefusedError:
        return False
    except OSError as error:
        raise StepFailed(f"cannot verify port {port}: {error}") from error


def close_maintenance(work: Work, q: Shell | None) -> None:
    # A dropped reply is normal when telnetd exits. Only explicit refusal proves closure.
    # The verification connection itself may have died. If the listener is
    # still open, allow one fresh connection solely for shutdown (never POST).
    fresh = False
    for _ in range(5):
        try:
            if q is None and not fresh:
                time.sleep(1)
                if not port_open(work.camera, 23):
                    return
                fresh = True
                q = work.shell()
            if q is not None:
                q.socket.sendall(b"killall telnetd\n")
                q.wait_closed(2)
        except (OSError, StepFailed) as error:
            print(f"Maintenance shutdown uncertain: {error}", file=sys.stderr)
        finally:
            if q is not None:
                q.close()
                q = None
        time.sleep(1)
        if not port_open(work.camera, 23):
            return
    raise StepFailed("maintenance port 23 still open; close it manually now")


@contextmanager
def maintenance(work: Work, *, enable: bool = False, expected_boot: str | None = None):
    # Older firmware caches maintenance readiness until reboot. Only a successful reboot
    # hands the open listener to verify. Never use this on the flash/recovery boot.
    q = None
    # Do not send killall to an unconfirmed host (e.g. a recycled DHCP
    # lease), or to an old boot that might still need its recovery shell.
    cleanup = enable
    try:
        if enable:
            response = work.request("maintenance/enable", "POST")
            work.path("maintenance-after.json").write_text(response)
        q = work.shell()
        if not enable:
            require(q.run("cat /proc/sys/kernel/random/boot_id") == expected_boot,
                    "unexpected boot; check the camera address and maintenance listener manually")
            cleanup = True
        yield q
        cleanup = not enable
    finally:
        if cleanup:
            close_maintenance(work, q)
        elif q is not None:
            q.close()


def step_verify(work: Work, relay_ssh: str | None, relay_pin: str | None,
                relay_runtime: str = "docker", relay_address: str = "127.0.0.1:8558") -> None:
    backup, _ = checked_flash(work)
    check_receipt(work, backup["boot"])
    boot = work.path("new-boot.txt").read_text().strip()
    require(BOOT_ID.fullmatch(boot) and boot != backup["boot"], "new boot not confirmed; use status")
    with maintenance(work, expected_boot=boot) as q:
        meta = work.json("deployment.json")
        actual = q.read_binary("/dev/mtd6")
        require(actual == work.path("mtd6-home-after.bin").read_bytes(),
                "flash after the reboot differs from the verified write")
        require(meta["firmware_md5"] in q.run("md5sum /home/c220-firmware"), "wrong firmware running")
        require(meta["engine_md5"] in q.run("md5sum /home/c220-media-engine"), "wrong engine")
        for name in ("owner-before-checks.md5", "protected.before.md5"):
            for line in work.path(name).read_text().splitlines():
                want, path = line.split(None, 1)
                require(want in q.run("md5sum " + shlex.quote(path.strip())), f"{path} changed")
        require(q.run("grep -c media_signal /tmp/c220-firmware.log || true") == "0",
                "the media engine reported a fatal signal")
        require(q.run("cat /sys/class/gpio/gpio102/value") == "0", "the speaker amplifier is on")
        require(q.run("ps | grep -c '[c]220-media-engine'") == "1", "expected one media engine")
        log = q.run('grep -iE "PTZ|homing|centr" /tmp/c220-firmware.log || true')
        work.path("homing-verified.log").write_text(log + "\n")
        require("starting PTZ homing sweep" in log and "PTZ centred" in log
                and "centring did not finish" not in log, "PTZ homing did not complete")
        position = json.loads(work.request("ptz/position"))
        require(position.get("centering") is False, "PTZ still centring")
        require(json.loads(work.request("healthz")).get("ready") is True, "not ready")
        status = json.loads(work.request("status"))
        require(status.get("status") == "streaming"
                and status.get("api_tls", {}).get("enabled") is True, "not streaming over TLS")
        endpoint = status.get("endpoints", {}).get("rtsp", "")
        require(endpoint.startswith("rtsps://") and endpoint.endswith(f":{work.rtsps_port}/live"),
                "unexpected RTSPS endpoint")
        write_json(work.path("status-after.private.json"), status)
        print(f"PASS: flash, binaries, owner and protected files, one engine, no fatal "
              f"signals, amplifier off; PTZ at pan {position.get('pan')} tilt {position.get('tilt')}.")
        if relay_ssh:
            check_relay(work, relay_ssh, relay_pin, relay_runtime, relay_address)
    expected = {23: False, 554: False, 8080: True}
    expected[work.rtsps_port] = True
    ports = {port: port_open(work.camera, port) for port in expected}
    write_json(work.path("ports-after.json"), ports)
    require(ports == expected, f"port map {ports}")
    require(json.loads(work.request("healthz")).get("ready") is True, "not ready at the end")
    print(f"PASS: maintenance closed, HTTPS and RTSPS ({work.rtsps_port}) open.")


def check_relay(work: Work, host: str, pin: str | None, runtime: str = "docker",
                address: str = "127.0.0.1:8558") -> None:
    """Decode 60 frames through the MediaMTX relay, the camera's one direct consumer."""
    require(runtime in ("docker", "podman"), "unsupported relay runtime")
    require(re.fullmatch(r"[a-zA-Z0-9_][a-zA-Z0-9_.@-]*", host), "invalid SSH destination")
    target = re.fullmatch(r"[a-zA-Z0-9_.-]+:([0-9]{1,5})", address)
    require(target and 0 < int(target[1]) <= 65535, "expected relay host:port")
    expected = (work.config["cert_sha256"] if pin is None else pin).replace(":", "").lower()
    require(re.fullmatch(r"[0-9a-f]{64}", expected), "expected a SHA-256 relay pin")
    ssh = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", host]
    container = json.loads(subprocess.run(ssh + [f"{runtime} inspect c220-rtsps-relay"],
                                          capture_output=True, check=True, text=True, timeout=20).stdout)[0]
    environment = dict(item.split("=", 1) for item in container["Config"]["Env"] if "=" in item)
    found = environment.get("MTX_PATHS_C220_SOURCEFINGERPRINT", "").replace(":", "").lower()
    require(found == expected, "relay certificate pin not confirmed")
    require(environment.get("MTX_PATHS_C220_SOURCE", "").startswith("rtsps://"),
            "relay upstream is not RTSPS")
    ffmpeg = "docker exec frigate /usr/lib/ffmpeg/7.0/bin/ffmpeg" if runtime == "docker" else "ffmpeg"
    decode = subprocess.run(
        ssh + [f"timeout 45 {ffmpeg} -hide_banner "
               f"-loglevel error -nostdin -rtsp_transport tcp -i rtsp://{address}/c220 "
               "-map 0:v:0 -an -frames:v 60 -progress pipe:1 -f null -"],
        capture_output=True, text=True, timeout=60)
    work.path("decode-progress.log").write_text(decode.stdout)
    require(decode.returncode == 0 and re.search(r"^frame=60$", decode.stdout, re.M),
            "60-frame decode through the relay failed")
    print("PASS: 60 frames decoded through the certificate-pinned relay.")


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--work", type=Path, required=True, help="this deployment's private directory")
    parser.add_argument("--camera", default=os.environ.get("C220_CAMERA_IP"),
                        help="camera address (or C220_CAMERA_IP)")
    steps = parser.add_subparsers(dest="step", required=True)
    init = steps.add_parser("init", help="create the work directory")
    init.add_argument("--credentials", type=Path, required=True,
                      help="directory with standalone_auth.conf and the password files")
    init.add_argument("--cert", type=Path, required=True, help="the camera's TLS certificate")
    init.add_argument("--cert-sha256", required=True, help="independently verified DER SHA-256")
    init.add_argument("--home-md5", required=True, help="expected MD5 of /dev/mtd6 now")
    init.add_argument("--firmware-md5", required=True, help="expected /home/c220-firmware MD5 now")
    init.add_argument("--engine-md5", required=True, help="expected /home/c220-media-engine MD5 now")
    steps.add_parser("backup", help="fresh verified backups")
    build = steps.add_parser("build", help="the new /home image")
    build.add_argument("--firmware", type=Path,
                       default=Path(os.environ.get("CARGO_TARGET_DIR") or REPO / "target")
                       / TARGET / "release/c220-firmware")
    build.add_argument("--engine", type=Path, help="also replace the media engine")
    steps.add_parser("stage", help="upload and preflight; changes nothing")
    steps.add_parser("flash", help="write once and verify the readback")
    steps.add_parser("reboot", help="one reboot after a verified readback")
    steps.add_parser("status", help="read-only camera reconciliation; never enable maintenance or retry")
    verify = steps.add_parser("verify", help="post-reboot acceptance")
    verify.add_argument("--relay-ssh", help="SSH host running the MediaMTX relay")
    verify.add_argument("--relay-pin", help="expected relay pin, if not the camera certificate")
    verify.add_argument("--relay-runtime", choices=("docker", "podman"), default="docker",
                        help="Docker with Frigate ffmpeg, or Podman with native ffmpeg")
    verify.add_argument("--relay-address", default="127.0.0.1:8558", help="relay host:port as seen by ffmpeg")
    args = parser.parse_args(argv)
    if args.step == "verify" and not args.relay_ssh and (args.relay_pin is not None
            or args.relay_runtime != "docker" or args.relay_address != "127.0.0.1:8558"):
        parser.error("relay options require --relay-ssh")
    os.umask(0o077)
    try:
        if args.step == "init":
            step_init(args)
            return 0
        work = Work(args.work.resolve(), args.camera)
        if args.step == "backup":
            step_backup(work)
        elif args.step == "build":
            step_build(work, args.firmware, args.engine)
        elif args.step == "stage":
            step_stage(work)
        elif args.step == "flash":
            step_flash(work)
        elif args.step == "reboot":
            step_reboot(work)
        elif args.step == "status":
            step_status(work)
        elif args.step == "verify":
            step_verify(work, args.relay_ssh, args.relay_pin, args.relay_runtime, args.relay_address)
    except (StepFailed, OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        print("FAIL: " + str(error), file=sys.stderr)
        if args.step in ("flash", "reboot"):
            print("Do not retry, reflash or reboot. Use status for read-only checks.", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
