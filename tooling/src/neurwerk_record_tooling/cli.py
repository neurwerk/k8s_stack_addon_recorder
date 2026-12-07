import argparse
from pathlib import Path

from k8s_stack_tooling.addons import ContractError, load_manifest


def main() -> None:
    parser = argparse.ArgumentParser(description="List packages in the recorder release")
    parser.add_argument("root", type=Path)
    args = parser.parse_args()
    try:
        addon = load_manifest(args.root / "release/manifest.yaml")
        if addon.metadata.name != "neurwerk-record":
            raise ContractError("expected the neurwerk-record release")
    except ContractError as exc:
        parser.exit(1, f"{exc}\n")
    for package in addon.spec.packages:
        print(package.path)


if __name__ == "__main__":
    main()
