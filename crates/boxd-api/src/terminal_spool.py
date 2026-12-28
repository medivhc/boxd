"""Internal bounded recovery of killed async shell's existing spool."""
import json
import os
import re
import stat
import sys

BASE = "/tmp/boxd-logs"
CAP = 64 * 1024

def open_dir(task):
    if not re.fullmatch(r"task-[0-9a-f]{12}", task):
        raise ValueError("invalid internal task ID")
    fd = os.open(BASE, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    st = os.fstat(fd)
    if st.st_uid != os.geteuid() or st.st_mode & 0o022:
        os.close(fd)
        raise PermissionError("unsafe spool directory")
    return fd

def capture(task):
    result = {}
    ds = open_dir(task)
    try:
        for name, suffix in (("stdout", ".out"), ("stderr", ".err")):
            try:
                fd = os.open(task+suffix, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=ds)
                try:
                    st = os.fstat(fd)
                    if not stat.S_ISREG(st.st_mode) or st.st_nlink != 1:
                        continue
                    data = os.pread(fd, CAP, 0)
                    result[name] = data.decode("utf-8", "replace")
                    result[name+"_identity"] = [st.st_dev, st.st_ino]
                finally:
                    os.close(fd)
            except OSError:
                # Keep the other stream, but do not authorize cleanup of either.
                pass
    finally:
        os.close(ds)
    return result

def clean(task, identities):
    ds = open_dir(task)
    try:
        for stream, suffix in (("stdout", ".out"), ("stderr", ".err")):
            st = os.stat(task+suffix, dir_fd=ds, follow_symlinks=False)
            if (not stat.S_ISREG(st.st_mode) or st.st_nlink != 1 or
                    [st.st_dev, st.st_ino] != identities[stream+"_identity"]):
                raise ValueError("spool identity changed")
        for suffix in (".out", ".err"):
            os.unlink(task+suffix, dir_fd=ds)
    finally:
        os.close(ds)

if __name__ == "__main__":
    mode, task, *args = sys.argv[1:]
    if mode == "capture":
        print(json.dumps(capture(task), ensure_ascii=True))
    elif mode == "clean":
        clean(task, json.loads(args[0]))
    else:
        raise ValueError("invalid operation")
