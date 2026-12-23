#!/usr/bin/env python3
"""Compares tools.json with the latest release of each tool it pins, or moves it there.

    scripts/tool-pins.py check   # changes nothing
    scripts/tool-pins.py update  # downloads each newer archive, checks it, then writes tools.json

`check` wants each pin to be the release GitHub calls the latest, and each SHA-256 to be the one GitHub shows for that
archive. `update` hashes the archives itself, from the URLs ci-setup uses, and wants GitHub's SHA-256 to agree. It
writes only once every tool is read, and never moves a pin back.

Exit codes: 0 every pin is the latest release (after `update`: now), 1 one isn't, 2 bad usage, 3 it couldn't tell: a
release or tools.json couldn't be read. Reads GitHub's API at $GITHUB_API_URL, with $GITHUB_TOKEN if it is set.
"""
import argparse
import hashlib
import http.client
import json
import os
import re
import shutil
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MOST = 256 * 1024 * 1024  # as src/tools.rs
TRIES = 3


class CantTell(Exception):
    pass


# What a file or an answer of another shape raises where it is read.
SHAPE = (ValueError, LookupError, TypeError, AttributeError)


def why(e):
    return str(e) if isinstance(e, CantTell) else f"{type(e).__name__}: {e}"


def get(url, token=None):
    request = urllib.request.Request(url, headers={"User-Agent": "ci-setup-tool-pins"})
    if token:
        request.add_unredirected_header("Authorization", f"Bearer {token}")
    for left in reversed(range(TRIES)):
        try:
            with urllib.request.urlopen(request, timeout=30) as reply:
                body = reply.read(MOST + 1)
                whole = reply.headers.get("Content-Length")
            if len(body) > MOST:
                raise CantTell(f"{url}: larger than {MOST >> 20} MB")
            if whole is not None and int(whole) != len(body):
                raise OSError(f"{len(body)} of {whole} bytes came")
            return body
        except urllib.error.HTTPError as e:
            if e.code < 500 or not left:
                raise CantTell(f"{url}: the server answered {e.code}") from e
        except (OSError, http.client.HTTPException) as e:
            if not left:
                raise CantTell(f"{url}: {e}") from e
        time.sleep(1)


def number(version):
    """`1.2.3` as numbers to compare."""
    if not isinstance(version, str) or not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
        raise CantTell(f"{version!r} is not a version like 1.2.3")
    return tuple(int(part) for part in version.split("."))


def latest(name, owner):
    """The version of the latest release, and GitHub's SHA-256 of each of its files."""
    api = os.environ.get("GITHUB_API_URL") or "https://api.github.com"
    release = json.loads(get(f"{api}/repos/{owner}/{name}/releases/latest", os.environ.get("GITHUB_TOKEN")))
    version = release["tag_name"].removeprefix("v")
    number(version)
    return version, {asset["name"]: asset.get("digest") for asset in release["assets"]}


def judge(name, pin, releases, update):
    """What is wrong with a pin, if anything. With `update` a pin that is behind is moved instead."""
    version, digests = latest(name, releases.rsplit("/", 1)[1])
    pinned = pin["version"]
    if number(pinned) > number(version):
        return f"pins {pinned}, newer than the latest release {version}"
    if pinned != version and not update:
        return f"pins {pinned}, the latest release is {version}"
    if not pin["sha256"]:
        raise CantTell("no SHA-256 is pinned")
    sums = {}
    for target, sha256 in pin["sha256"].items():
        archive = f"{name}-{target}-v{version}.tar.gz"
        digest = digests.get(archive) or ""
        if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
            raise CantTell(f"release {version} has no {archive} with a SHA-256")
        sums[target] = digest.removeprefix("sha256:")
        if pinned == version:
            if sha256 != sums[target]:
                return f"pins SHA-256 {sha256} for {archive}, the release has {sums[target]}"
            continue
        actual = hashlib.sha256(get(f"{releases}/{name}/releases/download/v{version}/{archive}")).hexdigest()
        if actual != sums[target]:
            return f"{archive} has SHA-256 {actual}, GitHub shows {sums[target]}"
    if pinned != version:
        print(f"{name}: {pinned} -> {version}")
        pin.update(version=version, sha256=sums)
    else:
        print(f"{name}: {version}, the latest")
    return None


def write(path, text):
    """Replaces the file in one step, so that a stop halfway leaves the old one."""
    path = path.resolve()
    fd, new = tempfile.mkstemp(dir=path.parent, prefix=f".{path.name}.")
    try:
        with open(fd, "w", encoding="utf-8") as file:
            file.write(text)
        shutil.copymode(path, new)
        os.replace(new, path)
    except BaseException:
        os.unlink(new)
        raise


def main():
    parser = argparse.ArgumentParser(description="Keeps tools.json at the tools' latest releases.")
    parser.add_argument("command", choices=["check", "update"])
    parser.add_argument("--file", type=Path, default=ROOT / "tools.json", help="the pins (default: this repository's)")
    args = parser.parse_args()
    update = args.command == "update"

    code = 0
    try:
        text = args.file.read_text(encoding="utf-8")
        pins = json.loads(text)
        releases, tools = pins["releases"].rstrip("/"), pins["tools"]
        if not tools:
            raise CantTell("no tool is pinned")
    except (OSError, *SHAPE, CantTell) as e:
        print(f"::error::{args.file}: {why(e)}")
        return 3
    for name, pin in tools.items():
        try:
            wrong = judge(name, pin, releases, update)
        except (*SHAPE, CantTell) as e:
            print(f"::error::{name}: can't tell: {why(e)}")
            code = 3
            continue
        if wrong:
            print(f"::error::{name}: {wrong}")
            code = max(code, 1)
    if code and update:
        print(f"{args.file} is as it was")
    elif code == 1:
        print("To move the pins: scripts/tool-pins.py update")
    elif update:
        new = json.dumps(pins, indent=2) + "\n"
        if new != text:
            write(args.file, new)
    return code


if __name__ == "__main__":
    sys.exit(main())
