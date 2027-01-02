"""Executed only inside the sandbox, with /usr/bin/python3 -I."""
import errno
import json
import socket
import tempfile

try:
    with tempfile.TemporaryFile(dir="/work"):
        writable = True
except OSError as error:
    if error.errno not in (errno.EACCES, errno.EROFS):
        raise
    writable = False

with open("/usr/bin/env", "rb") as protected:
    protected.read(1)
try:
    with open("/usr/bin/env", "ab"):
        denied = False
except OSError as error:
    denied = error.errno in (errno.EACCES, errno.EROFS)

with socket.socket() as probe:
    probe.settimeout(1)
    offline = probe.connect_ex(("192.0.2.1", 443)) == errno.ENETUNREACH
print(json.dumps(dict(workspaceWritable=writable, protectedWriteDenied=denied,
                      networkDenied=offline)))
