import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LOGS = ROOT / "logs"
RUST_LOG = ROOT / "src" / "logging.rs"

SECRET_PATTERNS = [
    re.compile(r"github_pat_[A-Za-z0-9_]{10,}"),
    re.compile(r"q-ak=[A-Za-z0-9_-]{10,}"),
    re.compile(r"Authorization:\s*token\s+[0-9a-fA-F]{20,}"),
    re.compile(r"(?i)(?:password|secret|access_token)\s*[:=]\s*[^\s\[\]]{12,}"),
]


def check():
    src = RUST_LOG.read_text(encoding="utf-8")
    registry = re.findall(r'file_name:\s*"([^"]+\.log)"', src)
    channels = re.findall(r'Channel::(System|Operation|Ai)\s*=>\s*"([^"]+\.log)"', src)
    channel_files = [name for _, name in channels]
    missing = [f for f in channel_files if f not in registry]
    coverage = 100.0 if not missing and len(channel_files) == 3 else round(
        100.0 * (len(channel_files) - len(missing)) / max(1, len(channel_files)), 2
    )
    hits = 0
    scanned = 0
    if LOGS.is_dir():
        for p in sorted(LOGS.rglob("*")):
            if not p.is_file():
                continue
            scanned += 1
            text = p.read_text(encoding="utf-8", errors="replace")
            for pat in SECRET_PATTERNS:
                hits += len(pat.findall(text))
    print("REGISTERED={} COVERAGE={}% SECRET_HITS={} SCANNED_FILES={}".format(
        len(registry), coverage, hits, scanned
    ))
    return 0 if coverage == 100.0 and hits == 0 else 1


if __name__ == "__main__":
    sys.exit(check())
