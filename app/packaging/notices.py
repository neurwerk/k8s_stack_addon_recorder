"""Collect notices for the managed release binary's locked dependency graph."""
import json
import subprocess
import sys
from pathlib import Path

target, destination = sys.argv[1:]
metadata = json.loads(subprocess.check_output([
    "cargo", "metadata", "--locked", "--format-version", "1",
    "--no-default-features", "--filter-platform", target,
]))
with Path(destination).open("w", encoding="utf-8") as output:
    print(Path("LICENSES/pipecat-demo-BSD-2-Clause.txt").read_text(), file=output)
    for package in sorted(metadata["packages"], key=lambda item: item["name"]):
        if package["name"] == "neurwerk-record":
            continue
        print(package["name"], package["version"], package["license"], file=output)
        directory = Path(package["manifest_path"]).parent
        for path in sorted(directory.iterdir()):
            if path.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE", "THIRD_PARTY")):
                for file in sorted(path.rglob("*")) if path.is_dir() else [path]:
                    if file.is_file():
                        print(file.read_text(encoding="utf-8", errors="replace"), file=output)
