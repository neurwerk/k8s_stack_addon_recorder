"""Build a locally signed Finder app using Cargo and the macOS command line tools."""
import json
import re
from pathlib import Path
import shutil
import subprocess

root = Path(__file__).resolve().parents[1]
target = "aarch64-apple-darwin"
contents = root / "dist/neurwerk.record.app/Contents"


def run(*args, **kwargs):
    return subprocess.run(args, cwd=root, check=True, **kwargs)


identities = run("security", "find-identity", "-v", "-p", "codesigning",
                 capture_output=True, text=True).stdout
development = re.findall(r'^\s*\d+\)\s+([A-Fa-f0-9]{40})\s+"Apple Development:', identities, re.M)
if len(development) != 1:
    raise SystemExit("Local packaging requires one valid Apple Development signing identity.")

run("cargo", "build", "--locked", "--features", "direct-transcription")
binary = contents / "MacOS/neurwerk-record"
binary.parent.mkdir(parents=True, exist_ok=True)
run("lipo", root / "target/debug/neurwerk-record", "-verify_arch", "arm64")
replacement = binary.with_suffix(".new")
shutil.copy2(root / "target/debug/neurwerk-record", replacement)
replacement.replace(binary)
shutil.copy2(root / "macos/Info.plist", contents / "Info.plist")

metadata = json.loads(run("cargo", "metadata", "--locked", "--features", "direct-transcription", "--format-version", "1",
                          "--filter-platform", target, capture_output=True).stdout)
notices = contents / "Resources/Third Party Notices.txt"
notices.parent.mkdir(parents=True, exist_ok=True)
shutil.copy2(root / "icons/Recorder.icns", contents / "Resources/Recorder.icns")
with notices.open("w") as out:
    print((root / "LICENSES/pipecat-demo-BSD-2-Clause.txt").read_text(), file=out)
    for package in sorted(metadata["packages"], key=lambda p: p["name"]):
        if not package["source"] and package["name"] == "neurwerk-record":
            continue
        print(package["name"], package["version"], package["license"], file=out)
        directory = Path(package["manifest_path"]).parent
        for path in sorted(directory.iterdir()):
            if path.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE", "THIRD_PARTY")):
                files = sorted(path.rglob("*")) if path.is_dir() else [path]
                for file in files:
                    if file.is_file():
                        print(file.read_text(errors="replace"), file=out)
        print(file=out)

run("codesign", "--force", "--sign", development[0], contents.parent)
run("codesign", "--verify", "--strict", contents.parent)
