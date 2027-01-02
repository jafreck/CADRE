"""Both read-only verifiers must actually overlap to complete this rendezvous."""
import fcntl
import sys
import time
from pathlib import Path


def locked(file) -> bool:
    try:
        fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        return True
    fcntl.flock(file, fcntl.LOCK_UN)
    return False


def wait_for(file, held: bool) -> None:
    deadline = time.monotonic() + 5
    while locked(file) != held:
        if time.monotonic() >= deadline:
            raise TimeoutError("verification commands did not overlap")


with open("left") as left, open("right") as right:
    if sys.argv[1] == "left":
        fcntl.flock(left, fcntl.LOCK_EX)
        wait_for(right, True)
    else:
        wait_for(left, True)
        fcntl.flock(right, fcntl.LOCK_EX)
        wait_for(left, False)

if Path("value").read_text() != "fixed":
    sys.stderr.buffer.write(b"x" * 70000 + sys.argv[1].encode())
    sys.exit(11 if sys.argv[1] == "left" else 12)
