"""Build a Windows x64 MSI and matching publication archives."""
import os
import subprocess
import tomllib

from package_desktop import ROOT, OUT, TARGET, package


def main():
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    wix = ROOT / "target/wix/wix.exe"
    if not wix.exists():
        subprocess.run(["dotnet", "tool", "install", "wix", "--version", "5.0.2",
                        "--tool-path", wix.parent], cwd=ROOT, check=True)
    # Avoid a separate Visual C++ runtime prerequisite on clean Windows installs.
    env = dict(os.environ, CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS="-C target-feature=+crt-static")
    subprocess.run(["cargo", "build", "--locked", "--release", "-p", "rt-app",
                    "--target", TARGET], cwd=ROOT, env=env, check=True)
    package()
    output = OUT / f"RLiveTuner-{version}-x64.msi"
    subprocess.run([wix, "build", "tools/installer.wxs", "-arch", "x64",
                    "-d", f"Version={version}", "-pdbtype", "none", "-o", output],
                   cwd=ROOT, check=True)
    print(output)


if __name__ == "__main__":
    main()
