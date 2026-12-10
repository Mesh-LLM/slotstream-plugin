import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


def package(target: str) -> None:
    root = Path(__file__).resolve().parents[1]
    windows = target.endswith("-pc-windows-msvc")
    suffix = ".exe" if windows else ""
    name = "slotstream-plugin"
    binary = root / "target" / target / "release" / f"mesh-slotstream{suffix}"
    dist = root / "dist"
    dist.mkdir(exist_ok=True)

    with tempfile.TemporaryDirectory() as temporary_dir:
        temporary = Path(temporary_dir)
        stage = temporary / name
        stage.mkdir()
        command = f"{name}{suffix}"
        executable = stage / command
        shutil.copy2(binary, executable)
        for filename in ("README.md", "LICENSE"):
            shutil.copy2(root / filename, stage / filename)
        manifest = (root / "plugin.toml").read_text(encoding="utf-8")
        manifest = manifest.replace('name = "slotstream"', f'name = "{name}"')
        manifest = manifest.replace('command = "mesh-slotstream"', f'command = "{command}"')
        (stage / "plugin.toml").write_text(manifest, encoding="utf-8")
        result = subprocess.check_output(
            [executable, "--print-package-manifest"],
            env={**os.environ, "MESH_LLM_PLUGIN_NAME": name},
        )
        json.loads(result)
        (stage / "plugin-manifest.json").write_bytes(result)

        archive = Path(shutil.make_archive(
            str(dist / f"{name}-{target}"),
            "zip" if windows else "gztar",
            root_dir=temporary,
            base_dir=name,
        ))
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    archive.with_name(f"{archive.name}.sha256").write_bytes(
        f"{digest}  {archive.name}\n".encode("utf-8")
    )


if __name__ == "__main__":
    package(sys.argv[1])
