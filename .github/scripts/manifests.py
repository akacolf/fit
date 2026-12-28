"""Write what package managers need to know about a release.

    manifests.py <version> <directory with the packages> <directory to write to>

Writes fit.rb for Homebrew, fit.json for Scoop, and winget/ for winget. The checksums are
those in the .sha256 files next to the packages.
"""

import json
import sys
from pathlib import Path

REPO = "https://github.com/akacolf/fit"
ABOUT = "Version control for coding agents, on top of git"


def main():
    version, dist, out = sys.argv[1], Path(sys.argv[2]), Path(sys.argv[3])

    def package(target, kind="tar.gz"):
        name = f"fit-v{version}-{target}"
        checksum = (dist / f"{name}.{kind}.sha256").read_text().split()[0]
        assert len(checksum) == 64, name
        return name, f"{REPO}/releases/download/v{version}/{name}.{kind}", checksum

    def write(path, text):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8", newline="\n")

    write(out / "fit.rb", formula(package))
    write(out / "fit.json", scoop(version, package))
    for kind, text in winget(version, package).items():
        write(out / "winget" / f"akacolf.fit{kind}.yaml", text)


def formula(package):
    def branch(cpu, target):
        _, url, checksum = package(target)
        return f'    on_{cpu} do\n      url "{url}"\n      sha256 "{checksum}"\n    end\n'

    # The Linux binaries for musl need nothing of the system.
    return f'''class Fit < Formula
  desc "{ABOUT}"
  homepage "{REPO}"
  license "MIT"

  on_macos do
{branch("arm", "aarch64-apple-darwin")}{branch("intel", "x86_64-apple-darwin")}  end

  on_linux do
{branch("arm", "aarch64-unknown-linux-musl")}{branch("intel", "x86_64-unknown-linux-musl")}  end

  def install
    bin.install "fit"
  end

  def caveats
    <<~EOS
      To teach the coding agents on this computer to use fit:
        fit agents add
    EOS
  end

  test do
    assert_match version.to_s, shell_output("#{{bin}}/fit --version")
    system bin/"fit", "guide"
  end
end
'''


def scoop(version, package):
    cpus = {"64bit": "x86_64-pc-windows-msvc", "arm64": "aarch64-pc-windows-msvc"}
    architecture = {}
    for cpu, target in cpus.items():
        name, url, checksum = package(target, "zip")
        architecture[cpu] = {"url": url, "hash": checksum, "extract_dir": name}
    manifest = {
        "version": version,
        "description": ABOUT,
        "homepage": REPO,
        "license": "MIT",
        "suggest": {"sh, which runs git hooks": "git"},
        "architecture": architecture,
        "bin": "fit.exe",
        "notes": "To teach the coding agents on this computer to use fit: fit agents add",
    }
    return json.dumps(manifest, indent=4) + "\n"


def winget(version, package):
    schema = "1.10.0"

    def document(kind, lines):
        about = f"https://aka.ms/winget-manifest.{kind}.{schema}.schema.json"
        return "\n".join([
            f"# yaml-language-server: $schema={about}",
            "",
            "PackageIdentifier: akacolf.fit",
            f"PackageVersion: {version}",
            *lines,
            f"ManifestType: {kind}",
            f"ManifestVersion: {schema}",
            "",
        ])

    installers = []
    for cpu, target in [("x64", "x86_64-pc-windows-msvc"), ("arm64", "aarch64-pc-windows-msvc")]:
        name, url, checksum = package(target, "zip")
        installers += [
            f"- Architecture: {cpu}",
            "  NestedInstallerFiles:",
            f"  - RelativeFilePath: {name}\\fit.exe",
            "    PortableCommandAlias: fit",
            f"  InstallerUrl: {url}",
            f"  InstallerSha256: {checksum.upper()}",
        ]
    return {
        "": document("version", ["DefaultLocale: en-US"]),
        ".installer": document("installer", [
            "InstallerType: zip",
            "NestedInstallerType: portable",
            "Commands:",
            "- fit",
            "Installers:",
            *installers,
        ]),
        ".locale.en-US": document("defaultLocale", [
            "PackageLocale: en-US",
            "Publisher: akacolf",
            f"PublisherUrl: {REPO.rsplit('/', 1)[0]}",
            f"PublisherSupportUrl: {REPO}/issues",
            "PackageName: fit",
            f"PackageUrl: {REPO}",
            "License: MIT",
            f"LicenseUrl: {REPO}/blob/main/LICENSE",
            f"ShortDescription: {ABOUT}",
            "Moniker: fit-vcs",
            "Tags:",
            "- agents",
            "- cli",
            "- git",
            "- version-control",
            f"ReleaseNotesUrl: {REPO}/releases/tag/v{version}",
        ]),
    }


main()
