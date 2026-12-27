"""Exchange archives with the Trout program over stdin/stdout."""
import gzip
import io
import subprocess
import sys
import tarfile
import zipfile

NAME = ("reference/this-path-is-long-enough-to-require-a-pax-record-instead-of-"
        "the-fixed-width-name-field-of-the-ustar-header.txt")
DATA = bytes(range(256)) * 2


def run(op, data, status=0):
    proc = subprocess.run([sys.argv[1]], input=bytes([op]) + data, capture_output=True)
    assert proc.returncode == status, (op, proc.returncode, proc.stderr)
    return proc.stdout


with tarfile.open(fileobj=io.BytesIO(run(0, DATA)), mode="r:gz") as tar:
    assert tar.getnames() == [NAME]
    assert tar.getmember(NAME).mtime == 42
    assert tar.extractfile(NAME).read() == DATA

with zipfile.ZipFile(io.BytesIO(run(1, DATA))) as archive:
    assert [e.compress_type for e in archive.infolist()] == [0, 8]
    assert archive.read(NAME) == archive.read("deflated") == DATA

for method in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED):
    packet = io.BytesIO()
    with zipfile.ZipFile(packet, "w", compression=method) as archive:
        archive.comment = b"portable archive"
        archive.writestr(NAME, DATA)
    assert run(3, packet.getvalue()) == DATA


def make_tar(entry):
    packet = io.BytesIO()
    with tarfile.open(fileobj=packet, mode="w", format=tarfile.PAX_FORMAT) as tar:
        tar.addfile(entry, io.BytesIO(DATA))
    return gzip.compress(packet.getvalue())


info = tarfile.TarInfo(NAME)
info.size = len(DATA)
info.pax_headers = {"size": str(len(DATA))}
assert run(2, make_tar(info)) == DATA

for link_type in (tarfile.SYMTYPE, tarfile.LNKTYPE):
    link = tarfile.TarInfo(NAME)
    link.type = link_type
    link.linkname = "../outside"
    run(2, make_tar(link), status=3)
