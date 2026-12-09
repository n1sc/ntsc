"""Exercise the real ntsc package hook prompt with and without a terminal."""

import errno
import os
from pathlib import Path
import pty
import select
import subprocess
import sys
import time


PROMPT = b"Allow this script once? [y/N] "
ORDER_FILE = Path(".ntsc/hook-order")


def run_pkg(options=(), replies=(), *, action="install", piped=False, fail_hook=False):
    master, slave = pty.openpty()
    env = {
        **os.environ,
        "NO_COLOR": "1",
        "TEST_FAIL_HOOK": "1" if fail_hook else "0",
    }
    process = subprocess.Popen(
        [sys.argv[1], "pkg", action, *options],
        stdin=subprocess.PIPE if piped else slave,
        stdout=slave,
        stderr=slave,
        env=env,
    )
    os.close(slave)
    output = bytearray()
    sent = 0
    try:
        if piped:
            process.stdin.write(b"yes\nyes\n")
            process.stdin.close()
        deadline = time.monotonic() + 20
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([master], [], [], remaining)[0]:
                raise AssertionError(f"package manager timed out: {output!r}")
            try:
                data = os.read(master, 4096)
            except OSError as error:
                if error.errno != errno.EIO:
                    raise
                break
            if not data:
                break
            output.extend(data)
            while sent < len(replies) and output.count(PROMPT) > sent:
                os.write(master, replies[sent] + b"\n")
                sent += 1
        return process.wait(timeout=5), output.decode()
    finally:
        os.close(master)
        if process.poll() is None:
            process.kill()
            process.wait()


def main():
    code, output = run_pkg(piped=True)
    assert code == 0 and "Skipped 2 package post-install script(s)" in output, output
    assert not ORDER_FILE.exists()

    code, output = run_pkg(options=("--ignore-scripts",))
    assert code == 0 and PROMPT.decode() not in output, output
    assert not ORDER_FILE.exists()

    code, output = run_pkg(replies=(b"", b"n"))
    assert code == 0 and output.count(PROMPT.decode()) == 2, output
    assert not ORDER_FILE.exists()

    code, output = run_pkg(replies=(b"y", b"yes"))
    assert code == 0 and output.count(PROMPT.decode()) == 2, output
    assert "fixture" in output and "literal argument" in output and "file://" in output, output
    assert ORDER_FILE.read_text() == "fixture\nouter\n"
    ORDER_FILE.unlink()

    code, output = run_pkg(replies=(b"y", b"y"), fail_hook=True)
    assert code != 0 and 'Post-install script for "fixture" "1.0.0" failed' in output, output
    assert ORDER_FILE.read_text() == "fixture\n"
    assert Path(".ntsc/fixture/lib.nt").is_file()
    assert Path("neutron.lock").is_file()
    ORDER_FILE.unlink()

    code, output = run_pkg(action="update", replies=(b"yes", b"n"))
    assert code == 0 and output.count(PROMPT.decode()) == 2, output
    assert ORDER_FILE.read_text() == "fixture\n"
    ORDER_FILE.unlink()


if __name__ == "__main__":
    main()
