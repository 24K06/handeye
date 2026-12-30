import datetime
import json
import re
import shutil
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
VER = ROOT / "version.json"


def load():
    return json.loads(VER.read_text(encoding="utf-8"))


def show():
    cur = load()
    print("display={} build={} history={}".format(cur["display"], cur["build"], len(cur["history"])))


def bump(display):
    if not re.fullmatch(r"\d+\.\d+\.\d+", display):
        raise ValueError("display must be three-part numeric")
    cur = load()
    old = tuple(int(x) for x in cur["display"].split("."))
    new = tuple(int(x) for x in display.split("."))
    if new <= old:
        raise ValueError("display must strictly increase")
    key = "{}#{}".format(cur["display"], cur["build"])
    hist = list(cur["history"])
    if key not in hist:
        hist.append(key)
    if display in [h.split("#")[0] for h in hist]:
        raise ValueError("display already in history")
    build = int(cur["build"]) + 1
    ts = datetime.datetime.now().strftime("%Y%m%d_%H%M%S")
    bak = ROOT / ".workbuddy" / "backups" / ts / "version.json"
    bak.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(VER, bak)
    VER.write_text(
        json.dumps({"display": display, "build": build, "history": hist}, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )
    print("OK display={} build={} history={} backup={}".format(display, build, len(hist), bak.name))


if __name__ == "__main__":
    if len(sys.argv) == 2 and sys.argv[1] == "show":
        show()
    elif len(sys.argv) == 3 and sys.argv[1] == "bump":
        bump(sys.argv[2])
    else:
        print("usage: version.py show | bump X.Y.Z")
        sys.exit(2)
