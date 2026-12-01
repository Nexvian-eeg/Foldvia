#!/usr/bin/env python3
"""Generate THIRD_PARTY_NOTICES.md from the locked Cargo dependency graph."""
from __future__ import annotations

import argparse
import collections
import json
import pathlib
import subprocess

ROOT = pathlib.Path(__file__).resolve().parents[2]
WORKSPACE = ROOT / "src"


def cargo_metadata() -> dict:
    output = subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--locked"],
        cwd=WORKSPACE,
        text=True,
        encoding="utf-8",
    )
    return json.loads(output)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--output",
        type=pathlib.Path,
        default=ROOT / "THIRD_PARTY_NOTICES.md",
    )
    args = parser.parse_args()

    metadata = cargo_metadata()
    packages = [package for package in metadata["packages"] if package.get("source")]
    grouped: dict[str, list[dict]] = collections.defaultdict(list)
    for package in packages:
        grouped[package.get("license") or "NO LICENSE DECLARED"].append(package)

    lines = [
        "# Third-party notices",
        "",
        "Foldvia 折距 使用以下第三方 Rust crate。各 crate 的版权与许可归其作者所有，",
        "完整许可文本随对应 crate 源码分发；本项目不重新许可这些组件。",
        "",
        f"由 `src/Cargo.lock` 生成，共 {len(packages)} 个第三方包。重新生成：",
        "",
        "```sh",
        "cd src && python tools/third_party_notices.py",
        "```",
        "",
    ]
    for license_expr in sorted(grouped):
        lines.append(f"## {license_expr}")
        lines.append("")
        for package in sorted(
            grouped[license_expr], key=lambda item: (item["name"], item["version"])
        ):
            link = (
                package.get("repository")
                or package.get("homepage")
                or package.get("source", "")
            )
            link = link.removeprefix("registry+").removeprefix("git+")
            if link:
                lines.append(
                    f"- `{package['name']}` {package['version']} — <{link}>"
                )
            else:
                lines.append(f"- `{package['name']}` {package['version']}")
        lines.append("")

    args.output.write_text("\n".join(lines), encoding="utf-8")
    print(f"wrote {args.output} ({len(packages)} packages)")


if __name__ == "__main__":
    main()
