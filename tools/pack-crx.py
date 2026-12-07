#!/usr/bin/env python3
"""Pack extension/ into a CRX3 file signed with the NIRULINK extension key.

    python3 -I tools/pack-crx.py --key KEY.pem --out nirulink-extension.crx extension/

The key's public half is the "key" in extension/manifest.json and pins the
extension id; the script refuses a key that does not match it. The private
key is never part of the repository. The archive is deterministic (sorted
entries, fixed times), so the same sources and key give the same CRX.

Needs only python3 and the openssl command, no browser.
"""

import argparse
import base64
import hashlib
import io
import json
import os
import struct
import subprocess
import sys
import zipfile


def varint(n):
    out = bytearray()
    while True:
        b = n & 0x7F
        n >>= 7
        if n:
            out.append(b | 0x80)
        else:
            out.append(b)
            return bytes(out)


def field(number, payload):
    return varint(number << 3 | 2) + varint(len(payload)) + payload


def crx_id(public_der):
    digest = hashlib.sha256(public_der).hexdigest()[:32]
    return "".join(chr(ord("a") + int(c, 16)) for c in digest)


def archive(src):
    names = []
    for root, dirs, files in os.walk(src):
        dirs.sort()
        for f in sorted(files):
            path = os.path.join(root, f)
            names.append(os.path.relpath(path, src))
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", zipfile.ZIP_DEFLATED) as z:
        for name in sorted(names):
            info = zipfile.ZipInfo(name, date_time=(1980, 1, 1, 0, 0, 0))
            info.external_attr = 0o644 << 16
            info.compress_type = zipfile.ZIP_DEFLATED
            with open(os.path.join(src, name), "rb") as fh:
                z.writestr(info, fh.read())
    return buf.getvalue()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--key", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("src")
    a = ap.parse_args()

    public_der = subprocess.run(
        ["openssl", "pkey", "-in", a.key, "-pubout", "-outform", "DER"],
        check=True,
        capture_output=True,
    ).stdout
    with open(os.path.join(a.src, "manifest.json")) as fh:
        manifest = json.load(fh)
    if base64.b64decode(manifest.get("key", "")) != public_der:
        sys.exit("pack-crx: the key does not match the key in manifest.json")

    zipped = archive(a.src)
    the_id = crx_id(public_der)
    signed_data = field(1, bytes.fromhex(hashlib.sha256(public_der).hexdigest()[:32]))
    message = b"CRX3 SignedData\x00" + struct.pack("<I", len(signed_data)) + signed_data + zipped
    signature = subprocess.run(
        ["openssl", "dgst", "-sha256", "-sign", a.key],
        input=message,
        check=True,
        capture_output=True,
    ).stdout
    proof = field(1, public_der) + field(2, signature)
    header = field(2, proof) + field(10000, signed_data)
    tmp = a.out + ".tmp"
    with open(tmp, "wb") as out:
        out.write(b"Cr24" + struct.pack("<II", 3, len(header)) + header + zipped)
    os.replace(tmp, a.out)
    print(f"{a.out}: id {the_id}, version {manifest['version']}, {os.path.getsize(a.out)} bytes")


if __name__ == "__main__":
    main()
