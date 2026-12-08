"""
Check the packages that one example would publish, and install them together into a new project, where each must load.

Usage: check-packages.py <directory> <report>...

<directory> is an empty directory outside the repository, so that no setting
of the repository applies to the new projects. Each <report> holds what
`bimetal check --json` printed for one application of the example: its hosts,
with their packages, projects, and files. An application may import from
another one of the example, so each host's packages install together.
docs/internals/testing.md#the-examples says what each host's check covers.
"""

import json
import os
import pathlib
import shutil
import subprocess
import sys
import typing
import zipfile


class Package(typing.NamedTuple):
    """
    A host package of one application, as its report lists it.
    """

    project: pathlib.Path
    name: str
    files: list[str]


def fail(message: str) -> None:
    """
    Exit with a failure of the package check.

    Args:
        message: What failed.
    """
    sys.exit(f"package check failed: {message}")


def run(command: list[str], cwd: pathlib.Path) -> str:
    """
    Run a command, which on Windows may be a `.cmd` file such as npm's.

    Notes:
        Its stderr shows as it runs.

    Args:
        command: The program and its arguments.
        cwd: The directory to run it in.

    Returns:
        What the command printed to stdout.
    """
    executable = shutil.which(command[0]) or command[0]
    return subprocess.run([executable, *command[1:]], check=True, stdout=subprocess.PIPE, cwd=cwd, text=True).stdout


def check_python(packages: list[Package], directory: pathlib.Path) -> list[str]:
    """
    Build and check each wheel, and import every package from one new environment.

    Args:
        packages: The Python packages of the example.
        directory: An empty directory for the wheels and the environment.

    Returns:
        The wheels' file names.
    """
    wheels = []
    for package in packages:
        dist = directory / "dist" / package.name
        run(["uv", "build", "--quiet", "--wheel", "--out-dir", str(dist)], package.project)
        built = list(dist.glob("*.whl"))
        if len(built) != 1:
            fail(f"expected one wheel, found {built}")
        wheel = built[0]
        # The extension uses CPython's stable ABI from 3.11, so one wheel per
        # platform must serve every later Python.
        if "-cp311-abi3-" not in wheel.name:
            fail(f"{wheel.name} is not tagged for the stable ABI")
        contents = set(zipfile.ZipFile(wheel).namelist())
        for required in package.files:
            if required not in contents:
                fail(f"{wheel.name} lacks {required}")
        wheels.append(wheel)

    environment = directory / "environment"
    run(["uv", "venv", "--quiet", str(environment)], directory)
    python = environment / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
    run(["uv", "pip", "install", "--quiet", "--python", str(python), *map(str, wheels)], directory)
    for package in packages:
        # The environment's directory holds no source tree, so the import
        # finds the installed package.
        imported = run([str(python), "-c", f"import {package.name}; print({package.name}.__file__)"], environment)
        if not pathlib.Path(imported.strip()).resolve().is_relative_to(environment.resolve()):
            fail(f"{package.name} was imported from {imported.strip()}, not from the installed wheel")
    return [wheel.name for wheel in wheels]


def check_typescript(packages: list[Package], directory: pathlib.Path) -> list[str]:
    """
    Pack and check each tarball, and import every package from one new npm project.

    Args:
        packages: The npm packages of the example.
        directory: An empty directory for the tarballs and the project.

    Returns:
        The tarballs' file names.
    """
    tarballs = []
    for package in packages:
        [pack] = json.loads(
            run(["npm", "pack", "--json", "--ignore-scripts", "--pack-destination", str(directory)], package.project),
        )
        contents = {entry["path"] for entry in pack["files"]}
        for required in ["package.json", *package.files]:
            if required not in contents:
                fail(f"the npm tarball of {package.name} lacks {required}")
        stray = sorted(path for path in contents if path.startswith(("tests/", "node_modules/")))
        if stray:
            fail(f"the npm tarball of {package.name} ships {stray}")
        tarballs.append(pack["filename"])

    consumer = directory / "project"
    consumer.mkdir()
    (consumer / "package.json").write_text('{"private": true, "type": "module"}\n')
    # npm also installs the packages' peer dependencies, such as apache-arrow,
    # and takes those of another application from the tarballs beside them.
    run(["npm", "install", "--no-audit", "--no-fund", *(str(directory / tarball) for tarball in tarballs)], consumer)
    script = (
        "const [, name] = process.argv;"
        "const { fileURLToPath } = await import('node:url');"
        "const loaded = await import(name);"
        "await loaded.nativeReady;"
        "console.log(fileURLToPath(import.meta.resolve(name)));"
    )
    for package in packages:
        imported = run(["node", "--input-type=module", "-e", script, package.name], consumer).strip()
        if not pathlib.Path(imported).resolve().is_relative_to(consumer.resolve()):
            fail(f"{package.name} was imported from {imported}, not from the installed tarball")
    return tarballs


def main() -> None:
    """
    Check every host's packages in the reports.
    """
    directory = pathlib.Path(sys.argv[1])
    packages: dict[str, list[Package]] = {"python": [], "typescript": []}
    for report in sys.argv[2:]:
        for host in json.loads(pathlib.Path(report).read_text(encoding="utf-8"))["hosts"]:
            packages[host["host"]].append(Package(pathlib.Path(host["directory"]), host["package"], host["files"]))
    checks = {"python": check_python, "typescript": check_typescript}
    checked = []
    for host, listed in packages.items():
        if listed:
            destination = directory / host
            destination.mkdir(parents=True)
            checked.extend(checks[host](listed, destination))
    print(f"checked and installed {', '.join(checked)}")


if __name__ == "__main__":
    main()
