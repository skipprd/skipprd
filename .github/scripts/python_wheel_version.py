#!/usr/bin/env python3
"""Python wheel version is the engine git tag.

CI stamps pyproject.toml (PEP 440) and python/Cargo.toml (engine tag) from
GITHUB_REF_NAME before maturin. Production x.y.z → skippr==x.y.z. Beta
x.y.z-beta-N → pyproject x.y.zbN, cargo x.y.z-beta-N (Cargo rejects xbN).
Tag 16.0.10 must produce skippr-16.0.10-…, never skippr-16.0.0-10-… as
public 16.0.0. Already-published filenames are skipped; bump the engine
patch to publish again. Committed pyproject stays a dummy x.y.z.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))
from engine_tag import is_beta_engine_tag, is_engine_tag, pep440_version
from set_root_package_version import (
    replace_lockfile_package_version,
    replace_manifest_package_version,
)

PYPROJECT = ROOT / "pyproject.toml"
PYTHON_CARGO = ROOT / "python" / "Cargo.toml"
CARGO_LOCK = ROOT / "Cargo.lock"
PYPI_PROJECT = "skippr"
VERSION_RE = re.compile(r'(?m)^version\s*=\s*"([^"]+)"')
SEMVER_RE = re.compile(r"^\d+\.\d+\.\d+$")
PEP440_RE = re.compile(r"^\d+\.\d+\.\d+(b[1-9]\d*)?$")


def read_first_version(path: Path) -> str:
    match = VERSION_RE.search(path.read_text(encoding="utf-8"))
    if match is None:
        raise SystemExit(f"no version field in {path}")
    version = match.group(1)
    if not SEMVER_RE.fullmatch(version):
        raise SystemExit(f"version in {path} must be x.y.z, got: {version}")
    return version


def python_semver(pyproject: Path = PYPROJECT, cargo: Path = PYTHON_CARGO) -> str:
    pyproject_version = read_first_version(pyproject)
    cargo_version = read_first_version(cargo)
    if pyproject_version != cargo_version:
        raise SystemExit(
            f"python semver mismatch: {pyproject}={pyproject_version} {cargo}={cargo_version}"
        )
    return pyproject_version


def _replace_first_version(path: Path, version: str) -> None:
    text = path.read_text(encoding="utf-8")
    updated, count = re.subn(
        r'(?m)^(version\s*=\s*")[^"]+(")',
        rf"\g<1>{version}\g<2>",
        text,
        count=1,
    )
    if count != 1:
        raise SystemExit(f"failed updating python version in {path}")
    path.write_text(updated, encoding="utf-8")


def stamp_python_package_version(
    tag: str,
    pyproject: Path = PYPROJECT,
    cargo: Path = PYTHON_CARGO,
    lock: Path | None = None,
) -> None:
    """Stamp pyproject with PEP 440 and python/Cargo.toml with the engine tag."""
    if not is_engine_tag(tag):
        raise SystemExit(f"not an engine tag: {tag}")
    py_version = pep440_version(tag)
    if not PEP440_RE.fullmatch(py_version):
        raise SystemExit(f"python version must be x.y.z or x.y.zbN, got: {py_version}")
    _replace_first_version(pyproject, py_version)
    replace_manifest_package_version(cargo, "skipprd-python", tag)
    stamp_lock = CARGO_LOCK if lock is None and cargo.resolve() == PYTHON_CARGO.resolve() else lock
    if stamp_lock is not None and stamp_lock.is_file():
        replace_lockfile_package_version(stamp_lock, "skipprd-python", tag)


def python_version_for_tag(tag: str, pyproject: Path = PYPROJECT, cargo: Path = PYTHON_CARGO) -> str:
    """PyPI/PEP 440 spelling for this ref. Engine tags match the tag; else committed dummy."""
    if is_engine_tag(tag):
        return pep440_version(tag)
    return python_semver(pyproject=pyproject, cargo=cargo)


def prepare_ci_package_versions(
    ref_name: str | None = None,
    pyproject: Path = PYPROJECT,
    cargo: Path = PYTHON_CARGO,
    lock: Path | None = None,
) -> str:
    """Return the skipprd host stamp. Engine tags also stamp the skippr wheel semver."""
    tag = (ref_name if ref_name is not None else os.environ.get("GITHUB_REF_NAME", "")).strip()
    if is_engine_tag(tag):
        stamp_python_package_version(tag, pyproject=pyproject, cargo=cargo, lock=lock)
        return tag
    return python_semver(pyproject=pyproject, cargo=cargo)


def pypi_filenames(
    version: str,
    project: str = PYPI_PROJECT,
    urlopen=urllib.request.urlopen,
) -> set[str] | None:
    url = f"https://pypi.org/pypi/{project}/{version}/json"
    try:
        with urlopen(url, timeout=30) as response:
            payload = json.loads(response.read().decode("utf-8"))
    except urllib.error.HTTPError as exc:
        if exc.code == 404:
            return None
        raise
    return {item["filename"] for item in payload.get("urls", []) if "filename" in item}


def wheel_dist_dir() -> Path:
    configured = os.environ.get("SKIPPR_WHEEL_DIST")
    if configured:
        return Path(configured)
    sibling = Path("../dist")
    if sibling.is_dir():
        return sibling
    return Path("dist")


def local_wheels(dist: Path) -> list[Path]:
    return sorted(path for path in dist.glob("*.whl") if path.is_file())


WHEEL_NAME_RE = re.compile(
    r"^(?P<name>skippr)-(?P<version>\d+\.\d+\.\d+(?:b[1-9]\d*)?)(?:-(?P<build>\d[\w.]*))?-(?P<tags>.+)\.whl$"
)


def unpublished_wheels(dist: Path, published: set[str] | None) -> list[Path]:
    wheels = local_wheels(dist)
    if published is None:
        return wheels
    return [path for path in wheels if path.name not in published]


def parse_wheel_name(filename: str) -> re.Match[str] | None:
    return WHEEL_NAME_RE.fullmatch(filename)


def require_wheels_match_version(dist: Path, version: str) -> None:
    """Fail closed if a local wheel is not skippr==<git tag> (no PEP 427 dummy builds)."""
    wheels = local_wheels(dist)
    if not wheels:
        raise SystemExit(f"no skippr wheels under {dist}")
    for path in wheels:
        match = parse_wheel_name(path.name)
        if match is None:
            raise SystemExit(f"not a skippr wheel filename: {path.name}")
        if match.group("build"):
            raise SystemExit(
                f"PEP 427 build tags are illegal: {path.name} (git tag must be the wheel version, not {version} as a build on {match.group('version')})"
            )
        if match.group("version") != version:
            raise SystemExit(
                f"{path.name} version {match.group('version')} must equal git tag PEP 440 {version}"
            )


def wheels_to_publish(
    dist: Path,
    published: set[str] | None,
    version: str,
) -> list[Path]:
    """Upload missing platforms. Never rename a dummy 16.0.0 wheel into 16.0.0-N."""
    require_wheels_match_version(dist, version)
    return unpublished_wheels(dist, published)


def prune_published_wheels(dist: Path, unpublished: list[Path]) -> None:
    keep = {path.resolve() for path in unpublished}
    for path in local_wheels(dist):
        if path.resolve() not in keep:
            path.unlink()


def should_publish(version: str, *, unpublished: list[str] | list[Path]) -> bool:
    return version != "0.0.0" and len(unpublished) > 0


def pypi_has_version(
    version: str,
    project: str = PYPI_PROJECT,
    urlopen=urllib.request.urlopen,
) -> bool:
    return pypi_filenames(version, project=project, urlopen=urlopen) is not None


def main() -> None:
    parser = argparse.ArgumentParser(description="Read or gate the skippr Python wheel semver.")
    parser.add_argument(
        "--skip-if-published",
        action="store_true",
        help="Write needed=true/false when any local wheel filename is new on PyPI.",
    )
    args = parser.parse_args()
    tag = os.environ.get("GITHUB_REF_NAME", "").strip()
    version = python_version_for_tag(tag)
    if not args.skip_if_published:
        print(version)
        return
    dist = wheel_dist_dir()
    require_wheels_match_version(dist, version)
    published = pypi_filenames(version)
    missing = wheels_to_publish(dist, published, version)
    prune_published_wheels(dist, missing)
    needed = should_publish(version, unpublished=missing)
    output = os.environ.get("GITHUB_OUTPUT")
    if output:
        with open(output, "a", encoding="utf-8") as handle:
            handle.write(f"needed={str(needed).lower()}\n")
            handle.write(f"version={version}\n")
    print(f"python {version} publish needed={needed} unpublished={len(missing)}")


if __name__ == "__main__":
    main()
