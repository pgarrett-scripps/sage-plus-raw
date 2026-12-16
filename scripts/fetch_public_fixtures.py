"""Fetch small public regression acquisitions at an immutable upstream revision."""
import hashlib
import io
import json
import tarfile
from pathlib import Path
import urllib.request

root = Path(__file__).resolve().parent.parent
manifest = json.loads((root / "scripts/public-fixtures.json").read_text())
destination = root / "corpus/public"
destination.mkdir(parents=True, exist_ok=True)
base = (
    "https://raw.githubusercontent.com/ProteoWizard/pwiz/"
    + manifest["revision"]
    + "/pwiz/data/vendor_readers/Thermo/Reader_Thermo_Test.data/"
)
for name, expected in manifest["files"].items():
    path = destination / name
    if path.exists() and hashlib.sha256(path.read_bytes()).hexdigest() == expected:
        continue
    with urllib.request.urlopen(base + name, timeout=60) as response:
        data = response.read()
    if hashlib.sha256(data).hexdigest() != expected:
        raise RuntimeError(f"Fixture digest mismatch: {name}")
    path.write_bytes(data)
    print(f"Verified {name}")

# Acquisitions ProteoWizard keeps only inside a test archive. Each named member
# is read from the verified archive and checked against its own digest; it is
# written under its base name, never at a path taken from the archive.
archive_base = (
    "https://raw.githubusercontent.com/ProteoWizard/pwiz/"
    + manifest["revision"]
    + "/pwiz/data/vendor_readers/Thermo/"
)
for archive, spec in manifest.get("archives", {}).items():
    members = spec["members"]
    missing = [
        member
        for member, expected in members.items()
        if not (destination / Path(member).name).exists()
        or hashlib.sha256((destination / Path(member).name).read_bytes()).hexdigest() != expected
    ]
    if not missing:
        continue
    with urllib.request.urlopen(archive_base + archive, timeout=60) as response:
        data = response.read()
    if hashlib.sha256(data).hexdigest() != spec["sha256"]:
        raise RuntimeError(f"Fixture digest mismatch: {archive}")
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:bz2") as bundle:
        for member in missing:
            handle = bundle.extractfile(member)
            if handle is None:
                raise RuntimeError(f"Fixture missing from {archive}: {member}")
            content = handle.read()
            if hashlib.sha256(content).hexdigest() != members[member]:
                raise RuntimeError(f"Fixture digest mismatch: {member}")
            (destination / Path(member).name).write_bytes(content)
            print(f"Verified {member}")
