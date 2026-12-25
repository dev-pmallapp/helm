"""Regression tests for helm.resources and scripts/resources.json (#40).

#40: the manifest pinned Alpine package .apk versions, which Alpine deletes
from its mirror once superseded, so a fresh clone got a 404 for the kernels it
is meant to boot.  The fix pins files inside permanent releases/ tarballs, so
the archive source type must be able to pull individually checksummed members
out of a tarball, and entries that upstream no longer publishes must fail with
a clear error rather than an opaque wget/curl 404.
"""

import hashlib
import io
import json
import sys
import tarfile
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "python"))

from helm import resources  # noqa: E402


def _tarball(path: Path, members: dict[str, bytes]) -> None:
    with tarfile.open(path, "w:gz") as tf:
        for name, data in members.items():
            info = tarfile.TarInfo(name)
            info.size = len(data)
            tf.addfile(info, io.BytesIO(data))


def _sha(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


@pytest.fixture
def sandbox(tmp_path, monkeypatch):
    """Point helm.resources at a scratch manifest and assets dir, and make
    _fetch copy from a local file instead of using the network."""
    assets = tmp_path / "assets"
    manifest = tmp_path / "resources.json"
    monkeypatch.setattr(resources, "_ASSETS_DIR", assets)
    monkeypatch.setattr(resources, "_MANIFEST_PATH", manifest)
    fetched = []

    def fake_fetch(url, dest):
        fetched.append(url)
        dest.write_bytes(Path(url).read_bytes())

    monkeypatch.setattr(resources, "_fetch", fake_fetch)

    def write(entries):
        manifest.write_text(json.dumps({"resources": entries}))

    return assets, write, fetched


def test_archive_files_extracts_only_listed_members_with_per_file_sha(
    sandbox, tmp_path
):
    # #40: kernels live inside a permanent releases/ tarball, next to
    # hundreds of MB of unrelated apks, and share their extract_to directory
    # with other resources, so extraction must be selective.
    assets, write, _ = sandbox
    kernel, other = b"kernel-bytes", b"unrelated"
    tb = tmp_path / "rel.tar.gz"
    _tarball(tb, {"./boot/vmlinuz-x": kernel, "./apks/big.apk": other})
    write([{
        "id": "k", "source": {
            "type": "archive", "url": str(tb), "extract_to": "boot/linux",
            "files": {"boot/vmlinuz-x": {"sha256": _sha(kernel),
                                         "dest": "vmlinuz-x"}},
        },
    }])
    res = resources.obtain_resource("k")
    assert Path(res.path("vmlinuz-x")).read_bytes() == kernel
    assert not (assets / "boot/linux/apks").exists()


def test_archive_files_rejects_member_with_wrong_sha(sandbox, tmp_path):
    assets, write, _ = sandbox
    tb = tmp_path / "rel.tar.gz"
    _tarball(tb, {"./boot/vmlinuz-x": b"tampered"})
    write([{
        "id": "k", "source": {
            "type": "archive", "url": str(tb), "extract_to": "boot/linux",
            "files": {"boot/vmlinuz-x": {"sha256": _sha(b"genuine"),
                                         "dest": "vmlinuz-x"}},
        },
    }])
    with pytest.raises(resources.HelmResourceError, match="sha256 mismatch"):
        resources.obtain_resource("k")
    assert not (assets / "boot/linux/vmlinuz-x").exists()


def test_archive_files_is_not_satisfied_by_an_unrelated_resource_in_the_dir(
    sandbox, tmp_path
):
    # The old presence check was "extract_to is non-empty", which would skip
    # the download whenever another resource already populated the directory.
    assets, write, fetched = sandbox
    (assets / "boot/linux").mkdir(parents=True)
    (assets / "boot/linux/something-else").write_text("x")
    tb = tmp_path / "rel.tar.gz"
    _tarball(tb, {"./boot/vmlinuz-x": b"k"})
    write([{
        "id": "k", "source": {
            "type": "archive", "url": str(tb), "extract_to": "boot/linux",
            "files": {"boot/vmlinuz-x": {"sha256": _sha(b"k"),
                                         "dest": "vmlinuz-x"}},
        },
    }])
    resources.obtain_resource("k")
    assert fetched == [str(tb)]


def test_unavailable_resource_fails_with_clear_error_and_never_fetches(sandbox):
    assets, write, fetched = sandbox
    write([{
        "id": "gone", "source": {
            "type": "file", "url": "https://example.invalid/x", "sha256": "0" * 64,
            "dest": "x", "unavailable": "upstream no longer publishes this",
        },
    }])
    with pytest.raises(resources.HelmResourceError,
                       match="unavailable.*no longer publishes"):
        resources.obtain_resource("gone")
    assert fetched == []


def test_manifest_pins_no_package_apks():
    # #40: Alpine deletes superseded package versions, so an .apk URL is a
    # 404 waiting to happen.  Pin files inside releases/ tarballs instead.
    manifest = json.loads((ROOT / "scripts" / "resources.json").read_text())
    for r in manifest["resources"]:
        src = r["source"]
        assert src["type"] != "apk", r["id"]
        assert not src["url"].endswith(".apk"), r["id"]


def test_manifest_alpine_urls_are_versioned_release_tarballs():
    manifest = json.loads((ROOT / "scripts" / "resources.json").read_text())
    for r in manifest["resources"]:
        url = r["source"]["url"]
        if "alpinelinux.org" in url:
            assert "/releases/" in url, r["id"]
