"""Inspect a private test recording, never a source of workflow results."""
import struct
from pathlib import Path


def channels(path: Path) -> dict[int, bytearray]:
    assert path.stat().st_mode & 0o777 == 0o600
    data = {i: bytearray() for i in (1, 2, 3)}
    with path.open("rb") as f:
        assert f.read(6) == b"CADRE\x01"
        index = 0
        while header := f.read(11):
            seq, channel, size = struct.unpack(">QBH", header)
            assert seq == index and 0 < size <= 8192
            part = f.read(size)
            assert len(part) == size
            data[channel].extend(part)
            index += 1
    return data
