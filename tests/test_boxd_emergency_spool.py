import importlib.util
import os
from pathlib import Path
import shlex
import signal
import subprocess
import tempfile
import time
import unittest

SRC = Path(__file__).resolve().parents[1] / "crates/boxd-api/src"
spec = importlib.util.spec_from_file_location("terminal_spool", SRC/"terminal_spool.py")
spool = importlib.util.module_from_spec(spec)
spec.loader.exec_module(spool)

class Regression(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        spool.BASE = self.tmp.name
        self.task = "task-0123456789ab"

    def test_timeout_marker_and_cleanup(self):
        p = Path(spool.BASE)
        out, err = p/(self.task+".out"), p/(self.task+".err")
        # Existing wrapper shape: redirect user command; copy on normal exit only.
        cmd = f"( printf BEFORE; printf ERR >&2; sleep 30 ) >{shlex.quote(str(out))} 2>{shlex.quote(str(err))}; cat {shlex.quote(str(out))}"
        proc = subprocess.Popen(["/bin/sh", "-c", cmd], stdout=subprocess.PIPE, start_new_session=True)
        try:
            deadline = time.monotonic()+5
            while time.monotonic() < deadline:
                if out.exists() and err.exists() and out.read_bytes() == b"BEFORE" and err.read_bytes() == b"ERR":
                    break
                time.sleep(.02)
            else:
                self.fail("markers missing before timeout")
            os.killpg(proc.pid, signal.SIGTERM)
            got, _ = proc.communicate(timeout=3)
            self.assertEqual(got, b"")
            captured = spool.capture(self.task)
            self.assertEqual(captured["stdout"], "BEFORE")
            self.assertEqual(captured["stderr"], "ERR")
            spool.clean(self.task, captured)
            self.assertFalse(out.exists())
            self.assertFalse(err.exists())
        finally:
            if proc.poll() is None:
                os.killpg(proc.pid, signal.SIGKILL)
                proc.wait()

    def test_bounded_no_follow_and_id(self):
        p = Path(spool.BASE)
        out, err = p/(self.task+".out"), p/(self.task+".err")
        out.write_bytes(b"a"*100000)
        os.symlink("/etc/passwd", err)
        result = spool.capture(self.task)
        self.assertEqual(len(result["stdout"]), 65536)
        self.assertNotIn("stderr", result)
        with self.assertRaises((ValueError, KeyError)):
            spool.clean(self.task, result)
        self.assertTrue(out.exists())
        with self.assertRaises(ValueError):
            spool.capture("../other")

    def test_cleanup_identity_changed(self):
        p = Path(spool.BASE)
        out, err = p/(self.task+".out"), p/(self.task+".err")
        out.write_text("before")
        err.write_text("err")
        result = spool.capture(self.task)
        out.rename(p/"old")
        out.write_text("replacement")
        with self.assertRaises(ValueError):
            spool.clean(self.task, result)
        self.assertEqual(out.read_text(), "replacement")
        self.assertTrue(err.exists())

    def test_actual_shell_arg_boundary(self):
        if os.sysconf("SC_PAGESIZE") != 4096:
            self.skipTest("specific E2BIG boundary requires 4 KiB pages")
        # Current uploader passes hex inside one complete shell argument.
        prefix = "python3 -c 'assert len(bytes.fromhex(\""
        suffix = "\")) == 32768'"
        short = prefix + "ab"*32768 + suffix
        subprocess.run(["/bin/sh", "-c", short], check=True)
        oversized = prefix + "ab"*65536 + suffix
        with self.assertRaises(OSError) as caught:
            subprocess.run(["/bin/sh", "-c", oversized], check=True)
        self.assertEqual(caught.exception.errno, 7)  # E2BIG

if __name__ == "__main__":
    unittest.main()
