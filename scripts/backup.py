import datetime
import hashlib
import json
import shutil
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BACKUPS = ROOT / ".workbuddy" / "backups"
EXCLUDE = {".git", "target", "dist", ".workbuddy", "logs", "__pycache__"}


def sha256(path):
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def collect():
    files = []
    for p in ROOT.rglob("*"):
        rel = p.relative_to(ROOT)
        if any(part in EXCLUDE for part in rel.parts):
            continue
        if p.is_file():
            files.append(rel.as_posix())
    return sorted(files)


def backup(label="auto"):
    ts = datetime.datetime.now().strftime("%Y%m%d_%H%M%S")
    dest = BACKUPS / "{}_{}".format(ts, label)
    dest.mkdir(parents=True, exist_ok=False)
    manifest = {}
    for rel in collect():
        src = ROOT / rel
        dst = dest / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, dst)
        manifest[rel] = sha256(dst)
    (dest / "manifest.json").write_text(
        json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    print("BACKUP {} files={}".format(dest.name, len(manifest)))
    return dest


def restore(backup_dir):
    dest = Path(backup_dir)
    if not dest.is_absolute():
        dest = BACKUPS / dest
    manifest = json.loads((dest / "manifest.json").read_text(encoding="utf-8"))
    current = backup("pre_restore")
    for rel, expected in manifest.items():
        src = dest / rel
        if not src.is_file():
            raise RuntimeError("missing in backup: " + rel)
        if sha256(src) != expected:
            raise RuntimeError("backup hash mismatch: " + rel)
        dst = ROOT / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, dst)
        if sha256(dst) != expected:
            raise RuntimeError("restore hash mismatch: " + rel)
    removed = [rel for rel in collect() if rel not in manifest]
    for rel in removed:
        (ROOT / rel).unlink()
    print("RESTORE {} files={} removed={} pre_backup={}".format(dest.name, len(manifest), len(removed), current.name))


if __name__ == "__main__":
    if len(sys.argv) >= 2 and sys.argv[1] == "backup":
        backup(sys.argv[2] if len(sys.argv) > 2 else "auto")
    elif len(sys.argv) == 3 and sys.argv[1] == "restore":
        restore(sys.argv[2])
    else:
        print("usage: backup.py backup [label] | restore <backup_dir>")
        sys.exit(2)
