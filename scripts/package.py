#!/usr/bin/env python3
# Copyright (C) 2026 Luke Grandke
# SPDX-License-Identifier: GPL-3.0-or-later
# See LICENSE and NOTICE in the repository root.
"""Assemble dist/@extDB3/ from a cargo release build (stdlib only).

Usage:
  python3 scripts/package.py [--target-dir target/release] [--out dist/@extDB3]
                             [--bin PATH]

Copies the built library under the four drop-in filenames
(extDB3.dll / extDB3_x64.dll / extDB3.so / extDB3_x64.so — the non-_x64
names are byte-identical copies of the 64-bit build), the config
template, the addon PBO, the example sql_custom/ config, writes a
logs/ placeholder and SHA256SUMS.txt next to the output directory.

Licence conveyance: the GPL text (LICENSE), NOTICE (copyright holder,
GPLv3 section 7 FLOSS additional permission, PBO attribution), the
upstream extDB3-License.txt (CC BY-NC-ND 4.0) and
extDB3-License-FLOSS-Exception.txt, the licence texts of the vendored
mysql and mysql_common crates, and a THIRD-PARTY-NOTICES.txt generated from Cargo.lock (reads
licence texts from the local Cargo registry cache populated by
`cargo build`) are copied into licenses/ inside the package, plus a
SOURCE.txt at the package root naming the Corresponding Source
location, release tag and git commit for this build.
"""
import argparse
import hashlib
import os
import re
import shutil
import subprocess
import sys

REPO_URL = "https://github.com/tall1on/extDB-RS"
LICENSE_FILE_PREFIXES = (
    "LICENSE",
    "LICENCE",
    "COPYING",
    "COPYRIGHT",
    "NOTICE",
    "UNLICENSE",
)


def sha256(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def parse_cargo_lock(path: str):
    """Return [{name, version}] for every [[package]] in Cargo.lock."""
    try:
        with open(path, encoding="utf-8") as f:
            text = f.read()
    except OSError:
        return []
    packages = []
    for block in text.split("[[package]]")[1:]:
        m_name = re.search(r'^name = "([^"]+)"', block, re.M)
        m_version = re.search(r'^version = "([^"]+)"', block, re.M)
        if m_name and m_version:
            packages.append({"name": m_name.group(1), "version": m_version.group(1)})
    return packages


def cargo_registry_src_dirs():
    roots = []
    cargo_home = os.environ.get("CARGO_HOME")
    if cargo_home:
        roots.append(cargo_home)
    roots.append(os.path.join(os.path.expanduser("~"), ".cargo"))
    dirs = []
    for root in roots:
        src = os.path.join(root, "registry", "src")
        if os.path.isdir(src):
            for entry in sorted(os.listdir(src)):
                sub = os.path.join(src, entry)
                if os.path.isdir(sub):
                    dirs.append(sub)
    return dirs


def crate_license_expr(crate_dir: str):
    try:
        with open(os.path.join(crate_dir, "Cargo.toml"), encoding="utf-8", errors="replace") as f:
            text = f.read()
    except OSError:
        return None
    m = re.search(r'^license\s*=\s*"([^"]+)"', text, re.M)
    if m:
        return m.group(1)
    m = re.search(r'^license-file\s*=\s*"([^"]+)"', text, re.M)
    if m:
        return "license-file: " + m.group(1)
    return None


def crate_license_texts(crate_dir: str):
    texts = []
    try:
        names = sorted(os.listdir(crate_dir))
    except OSError:
        return texts
    for name in names:
        path = os.path.join(crate_dir, name)
        if not os.path.isfile(path):
            continue
        if not name.upper().startswith(LICENSE_FILE_PREFIXES):
            continue
        try:
            with open(path, encoding="utf-8", errors="replace") as f:
                body = f.read().strip()
        except OSError:
            continue
        if body:
            texts.append((name, body))
    return texts


def generate_third_party_notices(repo: str) -> str:
    lines = [
        "extDB-RS third-party notices",
        "=" * 72,
        "",
        "Generated at packaging time from Cargo.lock. Each entry lists",
        "the dependency name/version, its licence expression as declared",
        "in its Cargo.toml, and the full licence text(s) shipped in its",
        "crate source. extDB-RS itself is GPL-3.0-or-later (see the",
        "LICENSE file in this package); the vendored mysql and",
        "mysql_common crates are MIT OR Apache-2.0 (see the folders of",
        "the same name in this package).",
        "",
    ]
    reg_dirs = cargo_registry_src_dirs()
    packages = parse_cargo_lock(os.path.join(repo, "Cargo.lock"))
    for pkg in sorted(packages, key=lambda p: (p["name"], p["version"])):
        name, version = pkg["name"], pkg["version"]
        if name == "extdb3-rs":
            continue
        lines.append("=" * 72)
        lines.append(f"{name} {version}")
        crate_dir = None
        vendored = os.path.join(repo, "vendor", name)
        if os.path.isdir(vendored):
            crate_dir = vendored
        else:
            for reg in reg_dirs:
                candidate = os.path.join(reg, f"{name}-{version}")
                if os.path.isdir(candidate):
                    crate_dir = candidate
                    break
        if crate_dir is None:
            lines.append(
                "Licence: see the crate page at "
                f"https://crates.io/crates/{name}/{version} "
                "(crate source was not present in the local Cargo "
                "registry cache at packaging time)."
            )
            lines.append("")
            continue
        expr = crate_license_expr(crate_dir)
        lines.append(f"Licence: {expr if expr else 'see licence text(s) below'}")
        for fname, body in crate_license_texts(crate_dir):
            lines.append("")
            lines.append(f"--- {fname} ---")
            lines.append(body)
        lines.append("")
    return "\n".join(lines) + "\n"


def package_version(repo: str) -> str:
    try:
        with open(os.path.join(repo, "Cargo.toml"), encoding="utf-8") as f:
            text = f.read()
    except OSError:
        return "unknown"
    m = re.search(r'^\[package\].*?^version\s*=\s*"([^"]+)"', text, re.M | re.S)
    return m.group(1) if m else "unknown"


def git_commit(repo: str) -> str:
    try:
        result = subprocess.run(
            ["git", "rev-parse", "HEAD"],
            cwd=repo,
            capture_output=True,
            text=True,
            timeout=5,
            check=False,
        )
    except (OSError, subprocess.SubprocessError):
        return "unknown"
    commit = result.stdout.strip()
    return commit if result.returncode == 0 and commit else "unknown"


def copy_licenses(repo: str, out: str) -> None:
    lic_dir = os.path.join(out, "licenses")
    os.makedirs(lic_dir, exist_ok=True)
    for name in (
        "LICENSE",
        "NOTICE",
        "extDB3-License.txt",
        "extDB3-License-FLOSS-Exception.txt",
    ):
        shutil.copy2(os.path.join(repo, name), os.path.join(lic_dir, name))
        print(f"  licenses/{name}")
    for crate in ("mysql", "mysql_common"):
        crate_dir = os.path.join(lic_dir, crate)
        os.makedirs(crate_dir)
        for name in ("LICENSE-MIT", "LICENSE-APACHE"):
            shutil.copy2(
                os.path.join(repo, "vendor", crate, name),
                os.path.join(crate_dir, name),
            )
            print(f"  licenses/{crate}/{name}")
    with open(
        os.path.join(lic_dir, "THIRD-PARTY-NOTICES.txt"),
        "w",
        encoding="utf-8",
        newline="\n",
    ) as f:
        f.write(generate_third_party_notices(repo))
    print("  licenses/THIRD-PARTY-NOTICES.txt")

    version = package_version(repo)
    commit = git_commit(repo)
    with open(os.path.join(out, "SOURCE.txt"), "w", encoding="utf-8", newline="\n") as f:
        f.write(
            f"extDB-RS {version}\n"
            "\n"
            "This package is free software under GPL-3.0-or-later; see\n"
            "licenses/LICENSE and licenses/NOTICE in this package.\n"
            "\n"
            "Corresponding Source (GPLv3 section 6):\n"
            f"  Repository: {REPO_URL}\n"
            f"  Release tag: v{version}\n"
            f"  Source archive: {REPO_URL}/archive/refs/tags/v{version}.tar.gz\n"
            f"  Git commit: {commit}\n"
        )
    print("  SOURCE.txt")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--target-dir", default=os.path.join("target", "release"))
    ap.add_argument("--out", default=os.path.join("dist", "@extDB3"))
    ap.add_argument("--bin", default=None, help="explicit library path (overrides --target-dir discovery)")
    args = ap.parse_args()

    repo = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    out = args.out if os.path.isabs(args.out) else os.path.join(os.getcwd(), args.out)
    if os.path.isdir(out):
        shutil.rmtree(out)
    os.makedirs(out)

    # --- binaries -----------------------------------------------------
    candidates = []
    if args.bin:
        candidates.append(args.bin)
    else:
        candidates.append(os.path.join(args.target_dir, "extdb3.dll"))
        candidates.append(os.path.join(args.target_dir, "libextdb3.so"))
        candidates.append(os.path.join(args.target_dir, "extdb3.so"))
    found = [c for c in candidates if os.path.isfile(c)]
    if not found:
        print(f"error: no built library found in {candidates}", file=sys.stderr)
        return 1
    for src in found:
        if src.endswith(".dll"):
            names = ["extDB3.dll", "extDB3_x64.dll"]
        else:
            names = ["extDB3.so", "extDB3_x64.so"]
        for name in names:
            shutil.copy2(src, os.path.join(out, name))
            print(f"  {name}  <- {src}")

    # --- config template ------------------------------------------------
    shutil.copy2(os.path.join(repo, "packaging", "extdb3-conf.ini"), os.path.join(out, "extdb3-conf.ini"))

    # --- addon PBO --------------------------------------------------------
    addons = os.path.join(out, "addons")
    os.makedirs(addons)
    shutil.copy2(os.path.join(repo, "packaging", "addons", "extdb3.pbo"), os.path.join(addons, "extdb3.pbo"))

    # --- example sql_custom -------------------------------------------------
    custom_dst = os.path.join(out, "sql_custom")
    shutil.copytree(os.path.join(repo, "packaging", "sql_custom"), custom_dst)

    # --- logs placeholder -----------------------------------------------------
    logs = os.path.join(out, "logs")
    os.makedirs(logs)
    with open(os.path.join(logs, ".gitkeep"), "w") as f:
        f.write("extDB3 log files are written under logs/<Y>/<M>/<D>/<H>-<M>-<S>.log\n")

    # --- licences + source pointer -------------------------------------------
    copy_licenses(repo, out)

    # --- SHA256SUMS.txt (next to @extDB3) --------------------------------------
    parent = os.path.dirname(out)
    lines = []
    for root, _dirs, files in os.walk(out):
        for name in sorted(files):
            path = os.path.join(root, name)
            rel = os.path.relpath(path, parent).replace(os.sep, "/")
            lines.append(f"{sha256(path)}  {rel}")
    sums_path = os.path.join(parent, "SHA256SUMS.txt")
    with open(sums_path, "w") as f:
        f.write("\n".join(sorted(lines)) + "\n")

    print(f"packaged -> {out}")
    print(f"wrote    -> {sums_path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
