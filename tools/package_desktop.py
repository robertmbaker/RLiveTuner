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
KERNEL_DIR = "crates/rt-comms/kernels/fastecu"
KERNEL_RS = "crates/rt-comms/src/kernels.rs"
GUIDES = ("README", "start", "vehicles", "logging", "telemetry", "wideband",
          "diagnostics", "editor", "patching", "bench", "tuning", "sd", "automation", "troubleshooting")


def kernel_inputs():
    """Pin the eight Subaru ECU flash images and their upstream source together."""
    manifest = ROOT / KERNEL_DIR / "SHA256SUMS"
    pins = {}
    for line in manifest.read_text(encoding="ascii").splitlines():
        digest, filename = line.split()
        if not re.fullmatch(r"source\.zip|ssmk_(?:kline|can|can_tp)_sh(?:7055|7058|7058d_euro4|7059d_euro5)\.bin", filename):
            raise ValueError(f"Unexpected kernel bundle entry {filename}")
        if filename in pins:
            raise ValueError(f"Duplicate kernel entry {filename}")
        pins[filename] = digest
    if pins.get("source.zip") != "e9e1b34e11ecac2efab12bd6ea817854af8f777a0a20fe1cf730c7f9794f2707":
        raise ValueError("Review the upstream kernel source revision")
    catalog = (ROOT / KERNEL_RS).read_text(encoding="utf-8")
    images = re.findall(r'kernel!\(\s*"([^"]+)",\s*"([a-f0-9]{64})"', catalog)
    binaries = {name: sha for name, sha in pins.items() if name != "source.zip"}
    if len(binaries) != 8 or len(images) != 8 or dict(images) != binaries:
        raise ValueError("Kernel catalog and SHA256SUMS disagree")
    return {f"{KERNEL_DIR}/{name}": digest for name, digest in pins.items()}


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
             "tools/build_installer.py", "tools/installer.wxs",
             "tools/Korad-Output.ps1", "tools/Relay-Output.ps1",
             "LICENSES/Apache-2.0.txt", "LICENSES/BSL-1.0.txt", "LICENSES/GPL-3.0.txt"]
    # Use only tracked source paths, never a recursive copy of the working directory.
    # Include only PNGs linked by a published guide, once per shared screenshot.
    screenshots = set()
    for name in GUIDES:
        guide = f"docs/guide/{name}.md"
        files.append(guide)
        markdown = (ROOT / guide).read_text(encoding="utf-8")
        for image in re.findall(r"!\[[^\]\n]*\]\(([^)\n]+)\)", markdown):
            if not re.fullmatch(r"images/[a-z0-9-]+\.png", image):
                raise ValueError(f"Unexpected screenshot path in {guide}: {image}")
            screenshots.add(f"docs/guide/{image}")
    files.extend(sorted(screenshots))
    embedded = {"crates/rt-core/tests/data/mini_logger.xml"}
    embedded.update(f"crates/rt-core/src/push_v2_{name}.tsv" for name in (
        "a2tb000n", "a2tb000n_knock", "a2ui001l", "a2ui001l_large", "az1g202g"))
    files.extend(sorted(embedded))
    files += [p for p in run("git", "ls-files", "--", "crates").splitlines()
              if re.fullmatch(r"crates/rt-(agent|app|comms|core)/(Cargo\.toml|(src|tests)/.+\.rs)", p)]
    if "crates/rt-app/src/main.rs" not in files:
        raise ValueError("Run from a Git checkout with tracked Rust sources")
    pins = kernel_inputs()
    files.extend([*pins, f"{KERNEL_DIR}/SHA256SUMS", "crates/rt-comms/kernels/PROVENANCE.md"])
    for module in (KERNEL_RS, "crates/rt-app/src/tuning_workflow.rs"):
        if module not in files:
            files.append(module)
    notices.append((ROOT / "crates/rt-comms/kernels/PROVENANCE.md").read_text(encoding="utf-8"))
    notice_bytes = "\n\n".join(notices).encode()
    (OUT / "DEPENDENCY-NOTICES.txt").write_bytes(notice_bytes)
    staged = OUT / "RLiveTuner-source.zip.partial"
    with ZipFile(staged, "w", ZIP_DEFLATED) as src:
        for path in sorted(files):
            source = ROOT / path
            if source.is_symlink() or not source.resolve().is_relative_to(ROOT):
                raise ValueError(path)
            data = source.read_bytes()
            if path in pins and hashlib.sha256(data).hexdigest() != pins[path]:
                raise ValueError(f"Unexpected kernel or source digest for {path}")
            checked = data
            if path == KERNEL_RS:
                checked = data.replace(b'include_bytes!(concat!("../kernels/fastecu/", $file))', b'', 1)
            if path.endswith(".rs"):
                for ref in re.findall(rb'include_str!\("([^"]+)"\)', checked):
                    target = (source.parent / ref.decode()).resolve().relative_to(ROOT)
                    if target.as_posix() not in embedded:
                        raise ValueError(f"Review embedded file {target} in {path}")
                checked = re.sub(rb'include_str!\("[^"]+"\)', b'', checked)
            if path.endswith(".rs") and (re.search(rb"include_(bytes|str)!\s*[(\[{]", checked)
                                         or b":\\users\\" in checked.lower()):
                raise ValueError(f"Review external file reference in {path}")
            src.writestr(path, data)
        src.writestr("docs/license-inventory.tsv", inventory.getvalue())
        src.writestr("DEPENDENCY-NOTICES.txt", notice_bytes)
    staged.replace(OUT / "RLiveTuner-source.zip")
    print(f"Prepared {len(files)+2} source files and {len(metadata['packages'])-len(metadata['workspace_members'])} crates in {OUT}")


if __name__ == "__main__":
    package()
