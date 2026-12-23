#!/usr/bin/env python3
"""Verify that a cross-linked binary is a valid 64-bit little-endian x86_64 ELF executable."""
import struct
import sys
from pathlib import Path

ELF_MAGIC = b"\x7fELF"
ELFCLASS64 = 2
ELFDATA2LSB = 1
ET_EXEC = 2
ET_DYN = 3
EM_X86_64 = 62


def verify_elf64_x86_64(path: Path) -> None:
    data = path.read_bytes()
    if len(data) < 64:
        raise SystemExit(f"{path}: file too small to be ELF64 ({len(data)} bytes)")
    if data[:4] != ELF_MAGIC:
        raise SystemExit(f"{path}: invalid ELF magic {data[:4]!r}")
    ei_class = data[4]
    ei_data = data[5]
    if ei_class != ELFCLASS64 or ei_data != ELFDATA2LSB:
        raise SystemExit(f"{path}: expected ELF64 LSB, got class={ei_class} data={ei_data}")
    e_type, e_machine = struct.unpack_from("<HH", data, 16)
    if e_type not in (ET_EXEC, ET_DYN):
        raise SystemExit(f"{path}: expected executable ELF (ET_EXEC/ET_DYN), got e_type={e_type}")
    if e_machine != EM_X86_64:
        raise SystemExit(f"{path}: expected EM_X86_64 ({EM_X86_64}), got e_machine={e_machine}")
    kind = "PIE" if e_type == ET_DYN else "EXEC"
    print(f"OK {path.name}: ELF64 LSB x86_64 {kind} ({len(data)} bytes)")


def main() -> None:
    if len(sys.argv) < 2:
        raise SystemExit("usage: verify-cross-elf.py <binary>...")
    for arg in sys.argv[1:]:
        verify_elf64_x86_64(Path(arg))


if __name__ == "__main__":
    main()
