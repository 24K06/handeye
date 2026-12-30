"""HandEye 空跑环境自检：只查环境，不联网、不发布、不改业务代码。"""
import json, os, re, shutil, subprocess, sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CARGO_BIN = Path.home() / ".cargo" / "bin"
CMAKE_PORTABLE = ROOT / ".workbuddy/toolchain/cmake/bin/cmake.exe"
BS = chr(92)
PF86 = Path(os.environ.get("ProgramFiles(x86)", "C:/Program Files (x86)"))
CMAKE_VS = PF86 / "Microsoft Visual Studio/2022/BuildTools/Common7/IDE/CommonExtensions/Microsoft/CMake/CMake/bin/cmake.exe"
VBSWHERE = PF86 / "Microsoft Visual Studio/Installer/vswhere.exe"
WV_KEY = "HKLM:" + BS + "SOFTWARE" + BS + "WOW6432Node" + BS + "Microsoft" + BS + "EdgeUpdate" + BS + "Clients" + BS + "{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}"
results = []


def run(cmd, env=None):
    try:
        p = subprocess.run(cmd, capture_output=True, text=True, env=env, timeout=30)
        return p.returncode, (p.stdout or "").strip() or (p.stderr or "").strip()
    except Exception as e:
        return -1, str(e)


def check(name, ok, detail):
    results.append({"name": name, "ok": bool(ok), "detail": detail})
    print(f"[{'PASS' if ok else 'FAIL'}] {name}: {detail}")


def tool(name):
    p = shutil.which(name)
    if p:
        return p
    c = CARGO_BIN / (name + ".exe")
    return str(c) if c.is_file() else None


def main():
    env = dict(os.environ)
    env["PATH"] = str(CARGO_BIN) + os.pathsep + env.get("PATH", "")
    rustc, cargo, rustup = tool("rustc"), tool("cargo"), tool("rustup")
    for name, exe, arg, prefix in [
        ("rustc", rustc, "--version", "rustc 1.100.0"),
        ("cargo", cargo, "--version", "cargo 1.100.0"),
    ]:
        rc, out = run([exe, arg], env) if exe else (-1, name + " not found")
        check(name, rc == 0 and out.startswith(prefix), out)
    rc, out = run([rustup, "show", "active-toolchain"], env) if rustup else (-1, "rustup not found")
    check("rustup toolchain", rc == 0 and "stable-x86_64-pc-windows-msvc" in out, out)

    cmake = (shutil.which("cmake")
             or (str(CMAKE_VS) if CMAKE_VS.is_file() else None)
             or (str(CMAKE_PORTABLE) if CMAKE_PORTABLE.is_file() else None))
    rc, out = run([cmake, "--version"]) if cmake else (-1, "cmake not found")
    check("cmake", rc == 0 and "cmake version" in out, out.splitlines()[0] if out else "")

    rc, out = run(["powershell", "-NoProfile", "-Command", f"(Get-ItemProperty -Path '{WV_KEY}' -ErrorAction SilentlyContinue).pv"])
    check("WebView2 Runtime", rc == 0 and bool(re.match(r"^\d+\.\d+\.\d+\.\d+$", out)), out or "not found")

    if VBSWHERE.is_file():
        cmd = f"& '{VBSWHERE}' -all -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationVersion"
        rc, out = run(["powershell", "-NoProfile", "-Command", cmd])
        check("VS2022 C++ BuildTools", rc == 0 and bool(re.match(r"^\d+\.\d+\.\d+\.\d+$", out)), out or "VCTools component not found")
    else:
        check("VS2022 C++ BuildTools", False, "vswhere.exe not found")

    pat = re.compile(r"github_pat_[A-Za-z0-9_]{10,}|q-ak=[A-Za-z0-9_-]{10,}|Authorization:" + BS + "s*token" + BS + "s+[0-9a-f]{20,}")
    docs = ["AGENTS.md", "RULES.md", "环境清单.md", "HandEye-完整计划与验收标准.md"]
    hits = sum(1 for n in docs if (ROOT / n).is_file() and pat.search((ROOT / n).read_text(encoding="utf-8", errors="ignore")))
    check("凭证扫描", hits == 0, f"明文凭证命中文件数={hits}")

    passed = sum(1 for r in results if r["ok"])
    failed = len(results) - passed
    print(json.dumps({"passed": passed, "failed": failed, "results": results}, ensure_ascii=False))
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
