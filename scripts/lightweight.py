#!/usr/bin/env python3
"""HandEye 轻量指标实测（Windows 本机跑）。

口径（按 T-013 验收标准）：同一台机器、同一分辨率，启动 handeye idle 后空闲 5 分钟，
连续 3 次取均值，记录：空闲常驻内存、任务峰值、空闲 CPU、发布包体积。

用法：
  python scripts/lightweight.py --exe target\\release\\handeye.exe            # 正式实测（默认空闲 300 秒）
  python scripts/lightweight.py --exe ... --idle-wait 30                    # 缩短等待（试跑）
  python scripts/lightweight.py --selftest                                  # 只验证测量接口（CI 用）

输出：终端摘要 + 与脚本同目录的 轻量实测报告.md（含 3 次原始记录与均值、阈值判定）。
"""
import argparse
import ctypes
import json
import os
import subprocess
import sys
import time
from ctypes import wintypes
from pathlib import Path

THRESHOLDS = {
    "idle_mem_mb": 40.0,
    "peak_mem_mb": 120.0,
    "idle_cpu_pct": 0.5,
    "package_mb": 10.0,
}


class PROCESS_MEMORY_COUNTERS(ctypes.Structure):
    _fields_ = [
        ("cb", wintypes.DWORD),
        ("PageFaultCount", wintypes.DWORD),
        ("PeakWorkingSetSize", ctypes.c_size_t),
        ("WorkingSetSize", ctypes.c_size_t),
        ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
        ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
        ("PagefileUsage", ctypes.c_size_t),
        ("PeakPagefileUsage", ctypes.c_size_t),
    ]


def _kernel32():
    return ctypes.WinDLL("kernel32", use_last_error=True)


def _psapi():
    return ctypes.WinDLL("psapi", use_last_error=True)


PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
PROCESS_QUERY_INFORMATION = 0x0400
PROCESS_VM_READ = 0x0010


def open_process(pid):
    k32 = _kernel32()
    h = k32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
    if not h:
        h = k32.OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, False, pid)
    if not h:
        raise OSError("OpenProcess failed: %d" % ctypes.get_last_error())
    return h


def mem_mb(pid):
    h = open_process(pid)
    try:
        counters = PROCESS_MEMORY_COUNTERS()
        counters.cb = ctypes.sizeof(PROCESS_MEMORY_COUNTERS)
        ok = _psapi().GetProcessMemoryInfo(h, ctypes.byref(counters), counters.cb)
        if not ok:
            raise OSError("GetProcessMemoryInfo failed: %d" % ctypes.get_last_error())
        return counters.WorkingSetSize / 1048576.0, counters.PeakWorkingSetSize / 1048576.0
    finally:
        _kernel32().CloseHandle(h)


def cpu_seconds(pid):
    h = open_process(pid)
    try:
        creation = wintypes.FILETIME()
        exit_t = wintypes.FILETIME()
        kernel = wintypes.FILETIME()
        user = wintypes.FILETIME()
        ok = _kernel32().GetProcessTimes(
            h, ctypes.byref(creation), ctypes.byref(exit_t), ctypes.byref(kernel), ctypes.byref(user)
        )
        if not ok:
            raise OSError("GetProcessTimes failed: %d" % ctypes.get_last_error())
        to_s = lambda ft: ((ft.dwHighDateTime << 32) | ft.dwLowDateTime) / 1e7
        return to_s(kernel) + to_s(user)
    finally:
        _kernel32().CloseHandle(h)


def sample(spid, seconds=2.0):
    """Sample one process: (mem_mb, peak_mb, cpu_pct over the window)."""
    cpu0 = cpu_seconds(spid)
    t0 = time.perf_counter()
    time.sleep(seconds)
    cpu1 = cpu_seconds(spid)
    dt = time.perf_counter() - t0
    mem, peak = mem_mb(spid)
    pct = (cpu1 - cpu0) / dt * 100.0 if dt > 0 else 0.0
    return mem, peak, pct


def measure_once(exe, idle_wait_s, samples=3, sample_s=2.0):
    proc = subprocess.Popen([exe, "idle", "--seconds", str(idle_wait_s + 300)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        time.sleep(idle_wait_s)
        recs = []
        for _ in range(samples):
            mem, peak, cpu = sample(proc.pid, sample_s)
            recs.append({"idle_mem_mb": round(mem, 2), "peak_mem_mb": round(peak, 2), "idle_cpu_pct": round(cpu, 3)})
        return recs
    finally:
        try:
            proc.terminate()
            proc.wait(timeout=5)
        except Exception:
            proc.kill()


def package_mb(exe):
    return os.path.getsize(exe) / 1048576.0


def verdict(avg, pkg_mb):
    checks = {
        "idle_mem_mb": avg["idle_mem_mb"] <= THRESHOLDS["idle_mem_mb"],
        "peak_mem_mb": avg["peak_mem_mb"] <= THRESHOLDS["peak_mem_mb"],
        "idle_cpu_pct": avg["idle_cpu_pct"] <= THRESHOLDS["idle_cpu_pct"],
        "package_mb": pkg_mb <= THRESHOLDS["package_mb"],
    }
    return checks


def write_report(path, exe, idle_wait_s, rounds, avg, pkg_mb, checks):
    lines = [
        "# HandEye 轻量实测报告",
        "",
        "- 时间：%s" % time.strftime("%Y-%m-%d %H:%M:%S"),
        "- 程序：`%s`" % exe,
        "- 口径：空闲 %d 秒后连续 3 次采样取均值（每轮 3 次采样，间隔 2 秒）" % idle_wait_s,
        "- 阈值：空闲常驻内存 ≤40MB，任务峰值 ≤120MB，空闲 CPU ≤0.5%，发布包 ≤10MB",
        "",
        "## 原始记录",
        "",
        "| 轮次 | 空闲内存 MB | 峰值内存 MB | 空闲 CPU % |",
        "|---|---|---|---|",
    ]
    for i, r in enumerate(rounds, 1):
        lines.append("| %d | %s | %s | %s |" % (i, r["idle_mem_mb"], r["peak_mem_mb"], r["idle_cpu_pct"]))
    lines += [
        "",
        "## 均值与判定",
        "",
        "| 项 | 实测均值 | 阈值 | 结果 |",
        "|---|---|---|---|",
        "| 空闲常驻内存 | %.2f MB | ≤40 MB | %s |" % (avg["idle_mem_mb"], "通过" if checks["idle_mem_mb"] else "超限"),
        "| 任务峰值内存 | %.2f MB | ≤120 MB | %s |" % (avg["peak_mem_mb"], "通过" if checks["peak_mem_mb"] else "超限"),
        "| 空闲 CPU | %.3f %% | ≤0.5 %% | %s |" % (avg["idle_cpu_pct"], "通过" if checks["idle_cpu_pct"] else "超限"),
        "| 发布包体积 | %.2f MB | ≤10 MB | %s |" % (pkg_mb, "通过" if checks["package_mb"] else "超限"),
        "",
        "任一超限且无豁免决定 = 不通过；豁免须先在看板 add_decision 写明功能、实测占用与上限。",
        "",
    ]
    path.write_text("\n".join(lines), encoding="utf-8")


def selftest():
    try:
        mem, peak = mem_mb(os.getpid())
        cpu = cpu_seconds(os.getpid())
        print("LIGHT_SELFTEST ok mem_mb=%.2f peak_mb=%.2f cpu_s=%.3f" % (mem, peak, cpu))
        return 0
    except Exception as e:  # noqa: BLE001
        print("LIGHT_SELFTEST fail %s" % e)
        return 1


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--exe", default=str(Path("target") / "release" / "handeye.exe"))
    ap.add_argument("--idle-wait", type=int, default=300, help="启动后等待秒数（默认 300 = 5 分钟）")
    ap.add_argument("--rounds", type=int, default=3)
    ap.add_argument("--selftest", action="store_true")
    a = ap.parse_args()
    if a.selftest:
        return selftest()
    if os.name != "nt":
        print("LIGHT_ERR 只能在 Windows 实测")
        return 2
    if not os.path.isfile(a.exe):
        print("LIGHT_ERR 找不到程序：%s" % a.exe)
        return 2
    rounds = []
    for i in range(a.rounds):
        recs = measure_once(a.exe, a.idle_wait, samples=3)
        mem = sum(r["idle_mem_mb"] for r in recs) / len(recs)
        peak = sum(r["peak_mem_mb"] for r in recs) / len(recs)
        cpu = sum(r["idle_cpu_pct"] for r in recs) / len(recs)
        rounds.append({"idle_mem_mb": round(mem, 2), "peak_mem_mb": round(peak, 2), "idle_cpu_pct": round(cpu, 3)})
        print("LIGHT_ROUND %d %s" % (i + 1, json.dumps(rounds[-1])))
    avg = {
        "idle_mem_mb": round(sum(r["idle_mem_mb"] for r in rounds) / len(rounds), 2),
        "peak_mem_mb": round(sum(r["peak_mem_mb"] for r in rounds) / len(rounds), 2),
        "idle_cpu_pct": round(sum(r["idle_cpu_pct"] for r in rounds) / len(rounds), 3),
    }
    pkg = package_mb(a.exe)
    checks = verdict(avg, pkg)
    write_report(Path(__file__).with_name("轻量实测报告.md"), a.exe, a.idle_wait, rounds, avg, pkg, checks)
    ok = all(checks.values())
    print("LIGHT_AVG %s package_mb=%.2f ok=%s" % (json.dumps(avg), pkg, ok))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
