"""S4: which file system each partition of an emulator system image uses, and how full it is.

Reads a disk image (GPT, an Android super partition with LP metadata, or a bare file system) either
from a file or straight out of a system-image zip, without extracting it: a zip member is read
forward only, so every partition is visited in order of its offset.

usage: python -I partitions.py <image file>        e.g. .../android-30/default/x86_64/system.img
       python -I partitions.py <zip> <member>       e.g. x86_64-37.0_r06.zip x86_64/system.img
"""
import struct
import sys
import zipfile

SECTOR = 512
LP_GEOMETRY_MAGIC = 0x616C4467  # "gDla"
LP_HEADER_MAGIC = 0x414C5030  # "0PLA"
EXT4_MAGIC = 0xEF53
EROFS_MAGIC = 0xE0F5E1E2


class Reader:
    """Random access over a file, or forward-only access over a zip member (reopened to go back)."""

    def __init__(self, path, member=None):
        self.path, self.member, self.pos = path, member, 0
        self.zip = zipfile.ZipFile(path) if member else None
        self.f = self.zip.open(member) if member else open(path, "rb")
        self.size = self.zip.getinfo(member).file_size if member else self.f.seek(0, 2)

    def read_at(self, offset, n):
        if self.zip is None:
            self.f.seek(offset)
            return self.f.read(n)
        if offset < self.pos:
            self.f.close()
            self.f, self.pos = self.zip.open(self.member), 0
        while self.pos < offset:
            chunk = self.f.read(min(offset - self.pos, 16 << 20))
            if not chunk:
                return b""
            self.pos += len(chunk)
        data = self.f.read(n)
        self.pos += len(data)
        return data


def u16(b, o):
    return struct.unpack_from("<H", b, o)[0]


def u32(b, o):
    return struct.unpack_from("<I", b, o)[0]


def u64(b, o):
    return struct.unpack_from("<Q", b, o)[0]


def cstr(b):
    return b.split(b"\0", 1)[0].decode("ascii", "replace")


def mb(n):
    return f"{n / 1048576:,.1f} MB"


def gpt(r):
    head = r.read_at(SECTOR, SECTOR)
    if head[:8] != b"EFI PART":
        return None
    lba, count, size = u64(head, 72), u32(head, 80), u32(head, 84)
    table = r.read_at(lba * SECTOR, count * size)
    parts = []
    for i in range(count):
        e = table[i * size:(i + 1) * size]
        if e[:16] == b"\0" * 16:
            continue
        name = e[56:128].decode("utf-16-le").split("\0", 1)[0]
        first, last = u64(e, 32), u64(e, 40)
        parts.append((name, first * SECTOR, (last - first + 1) * SECTOR))
    return parts


def lp(r, base):
    """Logical partitions of a super partition starting at `base`: (name, group, offset, size)."""
    geometry = r.read_at(base + 4096, 4096)
    if len(geometry) < 64 or u32(geometry, 0) != LP_GEOMETRY_MAGIC:
        return None
    meta_at = base + 4096 + 2 * 4096  # reserved bytes, then the geometry and its backup
    header = r.read_at(meta_at, 256)
    if u32(header, 0) != LP_HEADER_MAGIC:
        raise SystemExit("LP geometry without an LP header")
    major, minor, header_size = u16(header, 4), u16(header, 6), u32(header, 8)
    tables_size = u32(header, 44)
    desc = {name: struct.unpack_from("<III", header, at) for name, at in
            (("partitions", 80), ("extents", 92), ("groups", 104), ("devices", 116))}
    tables = r.read_at(meta_at + header_size, tables_size)

    def entries(kind):
        off, num, size = desc[kind]
        return [tables[off + i * size: off + (i + 1) * size] for i in range(num)]

    extents = [(u64(e, 0), u32(e, 8), u64(e, 12)) for e in entries("extents")]
    groups = [(cstr(g[:36]), u64(g, 40)) for g in entries("groups")]
    devices = [(cstr(d[24:60]), u64(d, 16)) for d in entries("devices")]
    out = []
    for p in entries("partitions"):
        name, first, num, group = cstr(p[:36]), u32(p, 40), u32(p, 44), u32(p, 48)
        exts = extents[first:first + num]
        size = sum(sectors for sectors, _, _ in exts) * SECTOR
        offset = base + exts[0][2] * SECTOR if exts and exts[0][1] == 0 else None
        out.append((name, groups[group][0] if group < len(groups) else "?", offset, size, len(exts)))
    used = sum(size for _, _, _, size, _ in out)
    print(f"  LP metadata v{major}.{minor}; block devices {', '.join(f'{n} {mb(s)}' for n, s in devices)}; "
          f"groups {', '.join(f'{n} (max {mb(m)})' for n, m in groups)}; partitions use {mb(used)}")
    return out


def describe_fs(r, offset, size):
    sb = r.read_at(offset + 1024, 1024)
    if len(sb) >= 1024 and u16(sb, 56) == EXT4_MAGIC:
        block = 1024 << u32(sb, 24)
        blocks, free = u32(sb, 4), u32(sb, 12)
        inodes, free_inodes = u32(sb, 0), u32(sb, 16)
        compat, incompat, ro = u32(sb, 92), u32(sb, 96), u32(sb, 100)
        flags = []
        if compat & 0x20:
            flags.append("dir_index")
        if ro & 0x4000:
            flags.append("shared_blocks")
        if incompat & 0x80:
            flags.append("64bit")
        if incompat & 0x10000:
            flags.append("encrypt")
        if ro & 0x400:
            flags.append("metadata_csum")
        return (f"ext4, {mb(blocks * block)}, free {mb(free * block)} and {free_inodes:,} of {inodes:,} inodes"
                f"{'; ' + ', '.join(flags) if flags else ''}")
    if len(sb) >= 128 and u32(sb, 0) == EROFS_MAGIC:
        blksz = 1 << sb[12]
        incompat = u32(sb, 80)
        comp = "compressed" if incompat & 0x3 else "uncompressed"
        return f"EROFS, {mb(u32(sb, 36) * blksz)} used ({comp}, incompat {incompat:#x})"
    return f"unknown (first bytes {sb[:8].hex()})"


def main():
    r = Reader(*sys.argv[1:3])
    print(f"{sys.argv[-1]}: {mb(r.size)}")
    parts = gpt(r)
    if parts is None:
        parts = [("(whole image)", 0, r.size)]
    else:
        print("  GPT: " + ", ".join(f"{n} {mb(s)}" for n, _, s in parts))
    logical = []
    for name, offset, size in parts:
        found = lp(r, offset)
        if found is None:
            logical.append((name, "-", offset, size, 1))
        else:
            logical.extend(found)
    for name, group, offset, size, n_ext in sorted(logical, key=lambda p: p[2] if p[2] is not None else -1):
        what = describe_fs(r, offset, size) if offset is not None and size else "empty"
        print(f"  {name:<16} {mb(size):>12}  {what}")


if __name__ == "__main__":
    main()
