"""Python 3.11+. Build history-free Windows source and dependency ZIPs offline."""
import csv
import hashlib
import io
import json
from pathlib import Path
import re
import subprocess
import tomllib
from zipfile import ZipFile, ZIP_DEFLATED

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "target" / "publication"
TARGET = "x86_64-pc-windows-msvc"


def run(*args):
    return subprocess.check_output(args, cwd=ROOT).decode("utf-8")


def package():
    metadata = json.loads(run("cargo", "metadata", "--offline", "--locked", "--format-version",
                              "1", "--filter-platform", TARGET))
    pins = {(p["name"], p["version"]): p["checksum"]
            for p in tomllib.loads((ROOT / "Cargo.lock").read_text())["package"] if "checksum" in p}
    inventory = io.StringIO()
    rows = csv.writer(inventory, delimiter="\t", lineterminator="\n")
    rows.writerow(["crate", "version", "declared_license", "source"])
    notices = ["Windows dependency notices, including build and test dependencies.",
               "See LICENSES for shared Apache and Boost texts. Original archives in dependencies.zip.",
               "For dual licenses offering Apache-2.0, use that option. Retain all cumulative terms."]
    OUT.mkdir(parents=True, exist_ok=True)
    with ZipFile(OUT / "dependencies.zip", "w") as deps:
        for p in sorted(metadata["packages"], key=lambda x: (x["name"], x["version"])):
            if p["id"] in metadata["workspace_members"]:
                continue
            name, version, license_id = p["name"], p["version"], p["license"]
            root = Path(p["manifest_path"]).parent
            archive = root.parents[2] / "cache" / root.parent.name / (root.name + ".crate")
            if not license_id or hashlib.sha256(archive.read_bytes()).hexdigest() != pins[name, version]:
                raise ValueError(f"Review license or source checksum for {name} {version}")
            deps.write(archive, archive.name)
            url = f"https://crates.io/crates/{name}/{version}"
            rows.writerow([name, version, license_id, url])
            notices.append(f"\n=== {name} {version} | {license_id} | {url} ===")
            found = False
            for path in sorted(root.rglob("*")):
                if not path.is_file() or not (re.match(
                    r"^(copying|copyright|licen[cs]e|notice|unlicense)([._-]|$)", path.name, re.I)
                    or (name == "epaint_default_fonts" and path.suffix == ".txt")):
                    continue
                notices.append(path.relative_to(root).as_posix() + "\n" +
                               path.read_bytes().decode("utf-8", errors="replace"))
                found = True
            if not found:
                if "Apache-2.0" in license_id:
                    notices.append("See LICENSES/Apache-2.0.txt")
                elif license_id == "BSL-1.0":
                    notices.append("See LICENSES/BSL-1.0.txt")
                else:
                    raise ValueError(f"Missing license files for {name}")
    files = ["Cargo.toml", "Cargo.lock", "README.md", "LICENSE", "THIRD_PARTY.md",
             ".gitignore", ".gitattributes", "tools/package_desktop.py",
             "LICENSES/Apache-2.0.txt", "LICENSES/BSL-1.0.txt", "LICENSES/GPL-3.0.txt"]
    # Use only tracked source paths, never a recursive copy of the working directory.
    files += [p for p in run("git", "ls-files", "--", "crates").splitlines()
              if re.fullmatch(r"crates/rt-(agent|app|comms|core)/(Cargo\.toml|(src|tests)/.+\.rs)", p)]
    if "crates/rt-app/src/main.rs" not in files:
        raise ValueError("Run from a Git checkout with tracked Rust sources")
    notice_bytes = "\n\n".join(notices).encode()
    (OUT / "DEPENDENCY-NOTICES.txt").write_bytes(notice_bytes)
    staged = OUT / "RLiveTuner-source.zip.partial"
    with ZipFile(staged, "w", ZIP_DEFLATED) as src:
        for path in sorted(files):
            source = ROOT / path
            if source.is_symlink() or not source.resolve().is_relative_to(ROOT):
                raise ValueError(path)
            data = source.read_bytes()
            if path.endswith(".rs") and (b"include_bytes!" in data or b"include_str!" in data
                                         or b":\\users\\" in data.lower()):
                raise ValueError(f"Review external file reference in {path}")
            src.writestr(path, data)
        src.writestr("docs/license-inventory.tsv", inventory.getvalue())
        src.writestr("DEPENDENCY-NOTICES.txt", notice_bytes)
    staged.replace(OUT / "RLiveTuner-source.zip")
    print(f"Prepared {len(files)+2} source files and {len(metadata['packages'])-len(metadata['workspace_members'])} crates in {OUT}")


if __name__ == "__main__":
    package()
