"""Collects the license texts of everything that is compiled into the program.

Usage: python3 tools/licenses.py FILE
"""

import json
import pathlib
import subprocess
import sys
import tarfile

NAMES = ("license", "licence", "copying", "copyright", "notice", "unlicense")


def license_texts(package: pathlib.Path) -> dict[str, bytes]:
    """The license files of a package. Those of bundled C libraries are in folders or archives in it."""
    folders = [package, *(path for path in package.iterdir() if path.is_dir())]
    files = sorted(path for folder in folders for path in folder.iterdir() if path.is_file())
    texts = {}
    for file in files:
        name = file.relative_to(package).as_posix()
        if file.name.lower().startswith(NAMES):
            texts[name] = file.read_bytes()
        elif name.endswith(".tar.gz"):
            with tarfile.open(file) as archive:
                for member in archive:
                    path = pathlib.PurePosixPath(member.name)
                    if member.isfile() and len(path.parts) == 2 and path.name.lower().startswith(NAMES):
                        texts[f"{name}/{member.name}"] = archive.extractfile(member).read()
    return texts


def main() -> None:
    command = ["cargo", "metadata", "--format-version", "1", "--locked"]
    metadata = json.loads(subprocess.run(command, check=True, stdout=subprocess.PIPE).stdout)
    parts = []
    for package in sorted(metadata["packages"], key=lambda p: (p["name"], p["version"])):
        if package["id"] in metadata["workspace_members"]:
            continue
        folder = pathlib.Path(package["manifest_path"]).parent
        parts.append(f"{'=' * 80}\n{package['name']} {package['version']} ({package['license']})\n")
        for name, text in license_texts(folder).items():
            parts.append(f"--- {name}\n\n{text.decode(errors='replace').strip()}\n")
    pathlib.Path(sys.argv[1]).write_text("\n".join(parts), encoding="utf-8")


main()
