#!/usr/bin/env python3
"""Backs up our own AgentFlow instance. Not part of AgentFlow and not in its packages: anyone who
runs AgentFlow backs it up themselves (the owner, 2026-12-07: "lets extract the backup into a little
script that we won't ship. this script will continue backing up like we do now. if users use
agentflow by themselves, they are responsible for backing up").

    agentflow-backup [--config FILE] [--name WHAT] [--no-export]
    agentflow-backup [--config FILE] restore BACKUP

What it does, as the server did until then:
- copies the database to <data_dir>/backups/flow-<date>.db (once a day; with --name, e.g. before an
  install, flow-<date>-<time>-<what>.db), with SQLite's online backup, so the server keeps running;
  the copy is mode 600 and checked whole before it gets its name;
- keeps the notes, screenshots and vapid.key beside it in files-<...>/ (hard links: a stored file is
  never rewritten, so a link keeps it as it was, at no cost on the same disk). Not secret.key: a
  backup alone never reveals the GitHub tokens;
- keeps the last 14 daily backups and the last 5 named ones (the owner, 2027-01-02: 50 full copies
  had filled viber's disk), and says which older ones it deleted;
- then runs `agentflow export`, every project as Markdown in <data_dir>/export.

The timer runs it every hour; it makes the day's backup the first time, and does nothing after.

`restore` puts a backup back while AgentFlow is stopped; what it replaces is kept beside it, named
.before-restore-<time>. scripts/install.sh installs this as ~/.local/bin/agentflow-backup with a
daily timer (scripts/agentflow-backup.timer), and runs it before every install.

Standard library only (Python 3.11 or newer). SQLite only: when the instance moves to another
database, back that up with its own tools.
"""

import argparse
import os
import shutil
import socket
import sqlite3
import subprocess
import sys
import time
import tomllib
from pathlib import Path

KEEP_DAILY = 14
KEEP_NAMED = 5
FILE_DIRS = ("notes", "screenshots")
KEY_FILES = ("vapid.key",)
SPARE = 5 << 30  # the disk is shared with production: a copy leaves 5 GB free
DAILY_LEN = len("flow-2026-01-01.db")
SYSTEM_CONFIG = Path("/etc/agentflow/config.toml")


class Fail(Exception):
    pass


def home(p: str) -> Path:
    return Path(os.path.expanduser(p))


def load_config(arg: str | None) -> tuple[Path, dict]:
    if arg:
        path = Path(arg)
    elif os.environ.get("AGENTFLOW_CONFIG"):
        path = Path(os.environ["AGENTFLOW_CONFIG"])
    else:
        user = home("~/.config/agentflow/config.toml")
        path = SYSTEM_CONFIG if not user.exists() and SYSTEM_CONFIG.exists() else user
    with open(path, "rb") as f:
        return path, tomllib.load(f)


def stamp(minutes: bool) -> str:
    return time.strftime("%Y-%m-%d-%H%M" if minutes else "%Y-%m-%d", time.gmtime())


def files_of(db: Path) -> Path:
    return db.with_name("files-" + db.name.removeprefix("flow-").removesuffix(".db"))


def own_like(path: Path, owner: os.stat_result | None) -> None:
    """What root writes goes to the data folder's owner, so the server can read and use it."""
    if owner and os.geteuid() == 0:
        os.chown(path, owner.st_uid, owner.st_gid, follow_symlinks=False)


def room_for(where: Path, size: int) -> None:
    st = os.statvfs(where)
    free = st.f_bavail * st.f_frsize
    if free < size + SPARE:
        raise Fail(f"{free >> 30} GB free on the disk is too little: a copy needs its size and 5 GB to spare")


def check(path: Path) -> int:
    """The whole copy opens, is ours, and isn't damaged. Returns its schema version."""
    conn = sqlite3.connect(path)
    try:
        ok = conn.execute("PRAGMA integrity_check").fetchone()[0]
        if ok != "ok":
            raise Fail(f"{path} is damaged: {ok}")
        n = conn.execute(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name IN ('projects', 'records')"
        ).fetchone()[0]
        if n != 2:
            raise Fail(f"{path} isn't an AgentFlow database")
        return conn.execute("PRAGMA user_version").fetchone()[0]
    except sqlite3.DatabaseError as e:
        raise Fail(f"{path} doesn't open as a database: {e}") from e
    finally:
        conn.close()


def make_dir(path: Path, owner) -> None:
    path.mkdir(mode=0o700, parents=True, exist_ok=True)
    own_like(path, owner)


def link_tree(src: Path, dst: Path, owner) -> None:
    """Files linked (or copied, on another disk), folders made alike; dotfiles (unfinished
    uploads) and anything that isn't a plain file or folder left out."""
    make_dir(dst, owner)
    for e in os.scandir(src):
        if e.name.startswith("."):
            continue
        to = dst / e.name
        if e.is_dir(follow_symlinks=False):
            link_tree(Path(e.path), to, owner)
        elif e.is_file(follow_symlinks=False):
            try:
                os.link(e.path, to)
            except OSError:
                room_for(dst, e.stat().st_size)
                shutil.copyfile(e.path, to)
                own_like(to, owner)


def copy_private(src: Path, dst: Path, owner) -> None:
    shutil.copyfile(src, dst)
    os.chmod(dst, 0o600)
    own_like(dst, owner)


def backup(data: Path, name: str) -> Path | None:
    db = data / "flow.db"
    if not db.is_file():
        raise Fail(f"no database at {db}")
    out = data / "backups"
    owner = data.stat()
    make_dir(out, owner)
    if name:
        what = "".join(c if c.isascii() and (c.isalnum() or c in "-.") else "-" for c in name)[:60]
        path = out / f"flow-{stamp(True)}-{what}.db"
    else:
        path = out / f"flow-{stamp(False)}.db"
        if path.exists():
            prune(out)
            return None
    tmp = out / f".{path.name}.tmp"
    files = files_of(path)
    files_tmp = out / f".{files.name}.tmp"
    for p in (tmp,):
        p.unlink(missing_ok=True)
    shutil.rmtree(files_tmp, ignore_errors=True)
    try:
        src = sqlite3.connect(db.as_uri() + "?mode=ro", uri=True, timeout=10)
        try:
            pages, size = (src.execute(f"PRAGMA {p}").fetchone()[0] for p in ("page_count", "page_size"))
            room_for(out, pages * size)
            dst = sqlite3.connect(tmp)
            try:
                src.backup(dst)
                # A plain file: opening the copy later leaves no -wal or -shm beside it.
                dst.execute("PRAGMA journal_mode = DELETE")
            finally:
                dst.close()
        finally:
            src.close()
        os.chmod(tmp, 0o600)
        own_like(tmp, owner)
        check(tmp)
        make_dir(files_tmp, owner)
        for d in FILE_DIRS:
            if (data / d).is_dir():
                link_tree(data / d, files_tmp / d, owner)
        for k in KEY_FILES:
            if (data / k).is_file():
                copy_private(data / k, files_tmp / k, owner)
        shutil.rmtree(files, ignore_errors=True)
        files_tmp.rename(files)
        # The database copy gets its name last: a backup that is there is whole.
        tmp.rename(path)
    except BaseException:
        tmp.unlink(missing_ok=True)
        shutil.rmtree(files_tmp, ignore_errors=True)
        raise
    prune(out)
    return path


def prune(out: Path) -> None:
    names = sorted(n for n in os.listdir(out) if n.startswith("flow-") and n.endswith(".db"))
    daily = [n for n in names if len(n) == DAILY_LEN]
    named = [n for n in names if len(n) != DAILY_LEN]
    for group, keep in ((daily, KEEP_DAILY), (named, KEEP_NAMED)):
        for n in group[: max(0, len(group) - keep)]:
            (out / n).unlink(missing_ok=True)
            shutil.rmtree(files_of(out / n), ignore_errors=True)
            print(f"deleted the older backup {n}")


def export(config: Path) -> None:
    exe = os.environ.get("AGENTFLOW_BIN") or shutil.which("agentflow") or str(home("~/.local/bin/agentflow"))
    subprocess.run([exe, "--config", str(config), "export"], check=True, stdout=subprocess.DEVNULL)


def refuse_if_running(cfg: dict) -> None:
    listen = cfg.get("listen", "127.0.0.1:8790")
    host, _, port = listen.rpartition(":")
    host = host.strip("[]")
    if host in ("0.0.0.0", "::"):
        host = "127.0.0.1"
    try:
        socket.create_connection((host, int(port)), timeout=2).close()
        raise Fail(f"AgentFlow answers on {listen}: stop it first")
    except OSError:
        pass
    sock = cfg.get("admin_socket") or ""
    if not sock:
        run = os.environ.get("XDG_RUNTIME_DIR")
        sock = f"{run}/agentflow/admin.sock" if run else "/run/agentflow/admin.sock"
    s = socket.socket(socket.AF_UNIX)
    try:
        s.connect(os.path.expanduser(sock))
        raise Fail(f"AgentFlow answers on {sock}: stop it first")
    except OSError:
        pass
    finally:
        s.close()


def restore(data: Path, cfg: dict, backup_file: Path) -> None:
    refuse_if_running(cfg)
    db = data / "flow.db"
    owner = data.stat()
    files = files_of(backup_file)
    files = files if files.is_dir() else None
    tmp = data / ".flow.db.restore.tmp"
    ready: list[tuple[Path | None, Path]] = []  # (what comes from the backup or None, its place)
    try:
        copy_private(backup_file, tmp, owner)
        schema = check(tmp)
        if files:
            for d in FILE_DIRS:
                part = data / f".{d}.restore.tmp"
                shutil.rmtree(part, ignore_errors=True)
                if (files / d).is_dir():
                    link_tree(files / d, part, owner)
                    ready.append((part, data / d))
                else:
                    ready.append((None, data / d))
            for k in KEY_FILES:
                if (files / k).is_file():
                    part = data / f".{k}.restore.tmp"
                    copy_private(files / k, part, owner)
                    ready.append((part, data / k))
    except BaseException:
        tmp.unlink(missing_ok=True)
        for part, _ in ready:
            if part:
                shutil.rmtree(part, ignore_errors=True) if part.is_dir() else part.unlink(missing_ok=True)
        raise
    places = [db, Path(f"{db}-wal"), Path(f"{db}-shm")] + [dst for _, dst in ready]
    # One suffix for all of it, and one no earlier restore used.
    base = ".before-restore-" + stamp(True)
    aside = next(
        a
        for a in (base if n == 1 else f"{base}-{n}" for n in range(1, 1000))
        if not any(p.with_name(p.name + a).exists() for p in places)
    )
    moved = []
    for p in places:
        if p.exists() or p.is_symlink():
            p.rename(p.with_name(p.name + aside))
            moved.append(p.name)
    tmp.rename(db)
    for part, dst in ready:
        if part:
            part.rename(dst)
    print(f"restored {backup_file} (schema {schema})")
    if moved:
        print(f"what it replaced is kept beside it as <name>{aside}: {', '.join(moved)}")
    if not files:
        print("this backup has no files folder: notes, screenshots and keys were left as they are")
    print("start AgentFlow again; an older backup is brought up to date as it starts")


def main() -> int:
    ap = argparse.ArgumentParser(description="Back up (or restore) our own AgentFlow instance.")
    ap.add_argument("--config", help="AgentFlow's config.toml")
    ap.add_argument("--name", default="", help="a backup on request, e.g. pre-install (kept apart from the daily ones)")
    ap.add_argument("--no-export", action="store_true", help="skip the Markdown export")
    sub = ap.add_subparsers(dest="cmd")
    r = sub.add_parser("restore", help="put a backup back while AgentFlow is stopped")
    r.add_argument("backup", type=Path)
    a = ap.parse_args()
    try:
        config, cfg = load_config(a.config)
        data = home(cfg.get("data_dir", "~/.local/state/agentflow"))
        if a.cmd == "restore":
            restore(data, cfg, a.backup)
            return 0
        made = backup(data, a.name)
        print(made if made else "today's backup exists already")
        if made and not a.no_export:
            export(config)
        return 0
    except (Fail, OSError, sqlite3.Error, subprocess.CalledProcessError) as e:
        print(f"agentflow-backup: {e}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
