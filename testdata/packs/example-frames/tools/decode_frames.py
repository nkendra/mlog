"""Decodes a .frm file (a made-up binary format) to one line of text per record.

The format: b"FRM" and a version byte (1), then records of
  sequence (u32, big-endian), time in ms since 1970 (u64), level (u8: 0 DEBUG .. 3 ERROR),
  length (u8) and that many bytes of UTF-8 text.

mlog runs this as `python3 tools/decode_frames.py FILE` and shows what it prints. Errors go
to standard error with a non-zero exit, and mlog shows them with what was decoded so far.
"""

import struct
import sys
from datetime import datetime, timezone

LEVELS = ["DEBUG", "INFO", "WARN", "ERROR"]
HEAD = struct.Struct(">IQBB")


def main(path):
    out = sys.stdout
    with open(path, "rb") as f:
        data = f.read(4)
        if data != b"FRM\x01":
            sys.exit(f"{path}: not a version 1 frame file")
        offset = 4
        while True:
            head = f.read(HEAD.size)
            if not head:
                break
            if len(head) < HEAD.size:
                sys.exit(f"truncated record at byte {offset}")
            seq, ms, level, length = HEAD.unpack(head)
            text = f.read(length)
            if len(text) < length or level >= len(LEVELS):
                sys.exit(f"bad record at byte {offset}")
            when = datetime.fromtimestamp(ms / 1000, tz=timezone.utc)
            stamp = when.strftime("%Y-%m-%dT%H:%M:%S.") + f"{ms % 1000:03d}Z"
            out.write(f"{stamp} {LEVELS[level]:<5} #{seq} {text.decode('utf-8', 'replace')}\n")
            offset += HEAD.size + length


if __name__ == "__main__":
    main(sys.argv[1])
