#!/usr/bin/env python3
"""HandEye 一键发布（T-015）。

顺序固定，一步不过就停：
  1. 正式签名构建（sign_release.ps1，绝不出调试包）
  2. 验签（verify_signature.ps1，证书 Subject/指纹与 T-001 一致）
  3. 单包上传（一个发布条目只挂一个附件；附件数不为 1 就删掉整个条目重建）
  4. 写更新清单 update.json（发布仓可直读处）
  5. 清单回读核对（raw 读回来逐字段比）
  6. 下载包比对 SHA-256（用清单里的地址下载，比大小与哈希）
  7. 下载包签名一致性核对

未加 --publish 一律只干跑：不发发布条目、不传包、不写清单（发布动作数 = 0）。
凭证：GITEE_TOKEN 只从环境变量读，绝不打印、不写日志、不进命令行参数。

用法：
  python scripts/publish.py --dry-run
  python scripts/publish.py --publish --notes "本次更新要点"
  python scripts/publish.py --selftest          # 离线演练全部校验点与反例（CI 用）
"""
import argparse
import base64
import hashlib
import json
import os
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
VERSION = ROOT / "version.json"
DIST = ROOT / "dist"
REPO = "quartz-lab/B3"
RAW = "https://gitee.com/{}/raw/master/update.json".format(REPO)
WHITELIST = "https://gitee.com/{}/".format(REPO)
API = "https://gitee.com/api/v5"
BRANCH = "master"


def die(msg, code=1):
    print("PUBLISH_FAIL " + msg)
    sys.exit(code)


# ---------- 真实环境：命令与 HTTP ----------


def run_cmd(args):
    try:
        p = subprocess.run(args, capture_output=True, text=True)
    except OSError as e:
        return 1, "无法执行命令：{}".format(e)
    return p.returncode, (p.stdout or "") + (p.stderr or "")


def http(method, url, body=None, headers=None, timeout=120):
    req = urllib.request.Request(url, data=body, method=method)
    for k, v in (headers or {}).items():
        req.add_header(k, v)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return r.status, r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()
    except Exception as e:  # 网络层失败统一按取不到处理
        return 0, str(e).encode()


def multipart(fields, file_field, file_path):
    boundary = "----handeye" + os.urandom(8).hex()
    out = bytearray()
    for k, v in fields.items():
        out += "--{}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{}\r\n".format(boundary, k, v).encode()
    name = Path(file_path).name
    out += "--{}\r\nContent-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\nContent-Type: application/octet-stream\r\n\r\n".format(
        boundary, file_field, name
    ).encode()
    out += Path(file_path).read_bytes()
    out += "\r\n--{}--\r\n".format(boundary).encode()
    return bytes(out), "multipart/form-data; boundary={}".format(boundary)


# ---------- 发布器 ----------


class Publisher:
    def __init__(self, run, http):
        self.run = run  # (args) -> (rc, text)
        self.http = http  # (method, url, body, headers) -> (status, bytes)
        self.token_value = None

    # --- 凭证 ---

    def token(self):
        if self.token_value is None:
            t = os.environ.get("GITEE_TOKEN", "").strip()
            if not t:
                raise RuntimeError("缺少环境变量 GITEE_TOKEN")
            self.token_value = t
        return self.token_value

    # --- 1/2 构建与验签 ---

    def step_build_and_sign(self):
        rc, out = self.run(
            ["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(ROOT / "scripts" / "sign_release.ps1")]
        )
        if rc != 0:
            raise RuntimeError("签名构建失败：" + out.strip().splitlines()[-1] if out.strip() else "签名构建失败")
        line = ""
        for l in out.splitlines():
            if l.startswith("RELEASE_READY "):
                line = l
        if not line:
            raise RuntimeError("签名脚本没给出 RELEASE_READY")
        fields = dict(kv.split("=", 1) for kv in line[len("RELEASE_READY ") :].split() if "=" in kv)
        path = Path(fields["path"])
        if not path.exists():
            raise RuntimeError("签名包不存在：" + str(path))
        size = path.stat().st_size
        sha = hashlib.sha256(path.read_bytes()).hexdigest()
        if int(fields.get("bytes", -1)) != size or fields.get("sha256", "").lower() != sha:
            raise RuntimeError("签名包与脚本输出不一致（大小或哈希）")
        return {"path": path, "sha256": sha, "size": size, "display": fields["display"], "build": int(fields["build"])}

    def step_verify(self, path):
        rc, out = self.run(
            [
                "powershell",
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                str(ROOT / "scripts" / "verify_signature.ps1"),
                "-File",
                str(path),
            ]
        )
        if rc != 0 or "VERIFY_OK" not in out:
            raise RuntimeError("验签未通过（调试包/未签名/签名身份不符都会被拒）：" + out.strip().splitlines()[-1] if out.strip() else "验签未通过")
        return out.strip().splitlines()[-1]

    # --- 3 发布条目与附件 ---

    def _api(self, method, path, fields=None, raw_body=None, headers=None, is_form=True):
        url = API + path
        body = raw_body
        hdrs = dict(headers or {})
        if fields is not None and is_form:
            data = {"access_token": self.token()}
            data.update(fields)
            body = urllib.parse.urlencode(data).encode()
            hdrs["Content-Type"] = "application/x-www-form-urlencoded"
        elif fields is not None:
            data = {"access_token": self.token()}
            data.update(fields)
            body = body or json.dumps(data).encode()
            hdrs["Content-Type"] = "application/json"
        status, resp = self.http(method, url, body, hdrs)
        try:
            js = json.loads(resp.decode("utf-8", "ignore") or "null")
        except Exception:
            js = None
        return status, js

    def remote_manifest(self):
        status, body = self.http("GET", RAW, None, None)
        if status != 200:
            return None
        try:
            return json.loads(body.decode("utf-8"))
        except Exception:
            return None

    def create_release(self, display, notes):
        tag = "v" + display
        status, js = self._api(
            "POST",
            "/repos/{}/releases".format(REPO),
            {"tag_name": tag, "name": "HandEye " + display, "body": notes or "HandEye " + display, "prerelease": "false", "target_commitish": BRANCH},
        )
        if status not in (200, 201) or not isinstance(js, dict) or "id" not in js:
            raise RuntimeError("建发布条目失败 status={}".format(status))
        return js["id"]

    def upload_asset(self, release_id, path):
        body, ctype = multipart({"access_token": self.token()}, "file", path)
        status, resp = self.http(
            "POST", API + "/repos/{}/releases/{}/attach_files".format(REPO, release_id), body, {"Content-Type": ctype}
        )
        try:
            js = json.loads(resp.decode("utf-8", "ignore") or "null")
        except Exception:
            js = None
        return status, js

    def list_assets(self, release_id):
        status, js = self._api("GET", "/repos/{}/releases/{}/attach_files".format(REPO, release_id))
        if status != 200 or not isinstance(js, list):
            raise RuntimeError("读附件列表失败 status={}".format(status))
        return js

    def delete_release(self, release_id):
        self._api("DELETE", "/repos/{}/releases/{}".format(REPO, release_id))

    def step_upload_single(self, display, notes, exe_path):
        """一个发布条目只挂一个附件。附件数不是 1（重名传不上去等）就删掉整个条目重建，最多再来一次。"""
        for attempt in (1, 2):
            rid = self.create_release(display, notes)
            st, js = self.upload_asset(rid, exe_path)
            assets = self.list_assets(rid)
            if st in (200, 201) and len(assets) == 1 and assets[0].get("name") == Path(exe_path).name:
                return rid, assets[0]
            self.delete_release(rid)
            if attempt == 2:
                raise RuntimeError("附件数不是 1（{} 个），已删条目两次仍不成立".format(len(assets)))
        raise RuntimeError("unreachable")

    # --- 4/5/6/7 清单、回读、下载比对、签名 ---

    def put_manifest(self, text):
        status, js = self._api("GET", "/repos/{}/contents/update.json?ref={}".format(REPO, BRANCH), None)
        sha = js.get("sha") if (status == 200 and isinstance(js, dict)) else None
        fields = {
            "content": base64.b64encode(text.encode("utf-8")).decode(),
            "message": "chore: update manifest " + json.loads(text)["version"],
            "branch": BRANCH,
        }
        if sha:
            fields["sha"] = sha
            status, js2 = self._api("PUT", "/repos/{}/contents/update.json".format(REPO), fields)
        else:
            status, js2 = self._api("POST", "/repos/{}/contents/update.json".format(REPO), fields)
        if status not in (200, 201):
            raise RuntimeError("写清单失败 status={}".format(status))

    def read_back_manifest(self, expect):
        status, body = self.http("GET", RAW + "?t=" + str(int(time.time())), None, None)
        if status != 200:
            raise RuntimeError("清单回读失败 status={}".format(status))
        try:
            got = json.loads(body.decode("utf-8"))
        except Exception:
            raise RuntimeError("清单回读不是合法 JSON")
        for k in ("format", "version", "build", "url", "sha256", "size"):
            if got.get(k) != expect[k]:
                raise RuntimeError("清单回读不一致 字段={} 期望={} 实际={}".format(k, expect[k], got.get(k)))
        return got

    def step_download_and_check(self, manifest_url, sha, size):
        status, body = self.http("GET", manifest_url, None, None)
        if status != 200:
            raise RuntimeError("下载失败 status={}".format(status))
        if len(body) != size:
            raise RuntimeError("下载大小不符 期望={} 实际={}".format(size, len(body)))
        got = hashlib.sha256(body).hexdigest()
        if got != sha:
            raise RuntimeError("下载 SHA-256 不符")
        tmp = Path(os.environ.get("TEMP", "/tmp")) / "handeye_publish_download.exe"
        tmp.write_bytes(body)
        return tmp


# ---------- 主流程 ----------


def load_version():
    v = json.loads(VERSION.read_text(encoding="utf-8"))
    disp, build = v["display"], int(v["build"])
    parts = disp.split(".")
    if len(parts) != 3 or not all(p.isdigit() for p in parts):
        die("version.json 显示版不是三段式")
    return disp, build, v


def flow(p, dry, notes, disp, build):
    # 1 构建 + 签名
    try:
        meta = p.step_build_and_sign()
    except Exception as e:
        die("步骤1 正式签名构建：{}".format(e))
    print("[1/7] 签名构建 OK path={} size={} sha256={}".format(meta["path"], meta["size"], meta["sha256"]))

    # 2 验签
    try:
        line = p.step_verify(meta["path"])
    except Exception as e:
        die("步骤2 验签：{}".format(e))
    print("[2/7] 验签 OK " + line)

    # 反例：未签名的调试包必须被拒
    dbg = ROOT / "target" / "debug" / "handeye.exe"
    if dbg.exists():
        rc, out = p.run(
            ["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(ROOT / "scripts" / "verify_signature.ps1"), "-File", str(dbg)]
        )
        if rc == 0:
            die("反例不成立：未签名调试包居然验签通过")
        print("[2/7] 反例 OK 未签名调试包被拒（rc={}）".format(rc))

    if dry:
        print("[3/7] DRY-RUN 跳过：建发布条目 tag=v{} + 上传单包 {}".format(disp, meta["path"].name))
        print("[4/7] DRY-RUN 跳过：写 update.json（version={} build={} sha256={} size={}）".format(disp, build, meta["sha256"], meta["size"]))
        print("[5/7] DRY-RUN 跳过：raw 回读逐字段比对")
        print("[6/7] DRY-RUN 跳过：按清单地址下载并比 SHA-256")
        print("[7/7] DRY-RUN 跳过：下载包签名一致性核对")
        print("PUBLISH_DRY_OK 发布动作数=0")
        return 0

    # 3 只增不减：发布仓已有清单的内部号必须小于本次
    remote = p.remote_manifest()
    if remote and int(remote.get("build", 0)) >= build:
        die("步骤3 发布仓清单内部号 {} 不小于本次 {}，拒绝覆盖已发号".format(remote.get("build"), build))
    try:
        rid, asset = p.step_upload_single(disp, notes, meta["path"])
    except Exception as e:
        die("步骤3 单包上传：{}".format(e))
    url = (asset or {}).get("browser_download_url", "")
    if not url.startswith(WHITELIST):
        die("步骤3 附件下载地址不在白名单：{}".format(url or "(空)"))
    print("[3/7] 单包上传 OK release_id={} 附件=1 url={}".format(rid, url))

    # 4 写清单
    manifest = {
        "format": 1,
        "version": disp,
        "build": build,
        "url": url,
        "sha256": meta["sha256"],
        "size": meta["size"],
        "notes": notes,
        "published_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
    }
    text = json.dumps(manifest, ensure_ascii=False, indent=2) + "\n"
    try:
        p.put_manifest(text)
    except Exception as e:
        die("步骤4 写清单：{}".format(e))
    print("[4/7] 写清单 OK")

    # 5 回读
    try:
        got = p.read_back_manifest(manifest)
    except Exception as e:
        die("步骤5 清单回读：{}".format(e))
    print("[5/7] 清单回读一致 version={} build={}".format(got["version"], got["build"]))

    # 6 下载比对
    try:
        tmp = p.step_download_and_check(url, meta["sha256"], meta["size"])
    except Exception as e:
        die("步骤6 下载比对：{}".format(e))
    print("[6/7] 下载比对 OK size={} sha256={}".format(meta["size"], meta["sha256"]))

    # 7 下载包签名
    try:
        line = p.step_verify(tmp)
    except Exception as e:
        die("步骤7 下载包验签：{}".format(e))
    print("[7/7] 下载包验签 OK " + line)

    print("PUBLISH_OK version={} build={} url={}".format(disp, build, url))
    return 0


def _utf8_stdout():
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.reconfigure(encoding="utf-8", errors="replace")
        except Exception:
            pass


def main(argv=None):
    _utf8_stdout()
    ap = argparse.ArgumentParser()
    ap.add_argument("--dry-run", action="store_true")
    ap.add_argument("--publish", action="store_true")
    ap.add_argument("--notes", default="")
    ap.add_argument("--selftest", action="store_true")
    ap.add_argument("--plan", action="store_true")
    a = ap.parse_args(argv)
    if a.selftest:
        return selftest()
    if a.plan:
        print("PUBLISH_PLAN 顺序与校验点：")
        for line in (
            "1 正式签名构建 sign_release.ps1（只出正式签名包） → 校验脚本输出的 size/sha256 与文件实际一致",
            "2 验签 verify_signature.ps1 → 必须 VERIFY_OK；同时用未签名调试包验一次，必须被拒（反例）",
            "3 单包上传 → 建发布条目 → 传 1 个附件 → 读回附件列表必须正好 1 个且同名；不是 1 就删掉整个条目重建一次",
            "4 写更新清单 update.json（含格式、显示版、内部号、地址、sha256、字节数、说明、时间）",
            "5 清单回读 → raw 读回来逐字段比对 6 个字段",
            "6 下载比对 → 按清单地址下载，字节数与 SHA-256 都必须对上",
            "7 下载包验签 → 与步骤 2 同一身份",
            "前置：发布仓已有清单的内部号必须小于本次（只增不减，不覆盖已发号）；地址必须在白名单 https://gitee.com/quartz-lab/B3/",
        ):
            print("  " + line)
        print("PUBLISH_PLAN_OK 未加 --publish 时发布动作数=0")
        return 0

    dry = not a.publish
    if not dry and not a.dry_run and not os.environ.get("GITEE_TOKEN"):
        die("缺 GITEE_TOKEN，发布中止")

    disp, build, _ = load_version()
    print("PUBLISH_PLAN display={} build={} mode={}".format(disp, build, "DRY-RUN" if dry else "PUBLISH"))

    p = Publisher(run_cmd, http)

    return flow(p, dry, a.notes, disp, build)


# ---------- 离线演练（CI 用） ----------


class FakeHttp:
    """假 Gitee：记录调用顺序；只有写接口会真的改内部状态，用来验证干跑不发。"""

    def __init__(self, manifest=None, assets_after_upload=(1,), fail_readback=False, bad_download_sha=False, bad_url=False):
        self.calls = []
        self.manifest = manifest
        self.assets_seq = list(assets_after_upload)
        self.releases = {}
        self.next_id = 100
        self.fail_readback = fail_readback
        self.bad_download_sha = bad_download_sha
        self.bad_url = bad_url
        self.exe = b"FAKE-EXE-PAYLOAD"
        self.written = None

    @staticmethod
    def _form(body):
        out = {}
        for kv in (body or b"").decode("utf-8", "ignore").split("&"):
            if "=" in kv:
                k, v = kv.split("=", 1)
                out[urllib.parse.unquote_plus(k)] = urllib.parse.unquote_plus(v)
        return out

    def __call__(self, method, url, body=None, headers=None):
        self.calls.append((method, url))
        if method in ("POST", "PUT", "DELETE"):
            if url.endswith("/releases"):
                rid = self.next_id
                self.next_id += 1
                self.releases[rid] = []
                return 201, json.dumps({"id": rid}).encode()
            if "/attach_files" in url:
                rid = int(url.split("/releases/")[1].split("/")[0])
                disp = json.loads(VERSION.read_text(encoding="utf-8"))["display"]
                name = "handeye-v{}.exe".format(disp)
                base = "https://evil.example/" if self.bad_url else WHITELIST + "releases/download/v1/"
                self.releases.setdefault(rid, []).append(
                    {"id": 1, "name": name, "size": len(self.exe), "browser_download_url": base + name}
                )
                return 201, json.dumps(self.releases[rid][0]).encode()
            if method == "DELETE":
                rid = int(url.split("/releases/")[1])
                self.releases.pop(rid, None)
                return 204, b""
            if "/contents/update.json" in url:
                form = self._form(body)
                self.written = base64.b64decode(form.get("content", "")).decode("utf-8")
                self.manifest = json.loads(self.written)
                return 201, b'{"content":{}}'
        if method == "GET":
            if url.startswith(RAW):
                if self.manifest is None:
                    return 404, b"not found"
                m = dict(self.manifest)
                if self.fail_readback:
                    m["sha256"] = "0" * 64
                return 200, json.dumps(m).encode()
            if url.endswith("/attach_files"):
                rid = int(url.split("/releases/")[1].split("/")[0])
                have = self.releases.get(rid, [])
                n = self.assets_seq.pop(0) if self.assets_seq else len(have)
                if n <= 1:
                    return 200, json.dumps(have[:1]).encode()
                return 200, json.dumps(have * 2).encode()
            if "/contents/update.json" in url:
                return 404, b"{}"
            if "/releases/download/" in url:
                return 200, (b"TAMPERED" if self.bad_download_sha else self.exe)
        return 200, b"{}"


class FakeRun:
    def __init__(self, verify_ok=True, debug_verify_rc=1):
        self.verify_ok = verify_ok
        self.debug_verify_rc = debug_verify_rc
        self.calls = []

    def __call__(self, args):
        self.calls.append(args)
        joined = " ".join(args)
        if "sign_release.ps1" in joined:
            disp = json.loads(VERSION.read_text(encoding="utf-8"))["display"]
            build = json.loads(VERSION.read_text(encoding="utf-8"))["build"]
            p = DIST / ("handeye-v{}.exe".format(disp))
            p.parent.mkdir(exist_ok=True)
            p.write_bytes(b"FAKE-EXE-PAYLOAD")
            sha = hashlib.sha256(p.read_bytes()).hexdigest()
            return 0, "RELEASE_READY path={} sha256={} bytes={} display={} build={}\n".format(p, sha, p.stat().st_size, disp, build)
        if "verify_signature.ps1" in joined:
            if "target" in joined and "debug" in joined:
                return self.debug_verify_rc, "VERIFY_FAIL unsigned\n"
            if not self.verify_ok:
                return 1, "VERIFY_FAIL signature_status=NotSigned\n"
            return 0, "VERIFY_OK subject=CN=HandEye Self-Signed, O=HandEye thumbprint=AA status=Valid\n"
        return 1, "unknown cmd"


def selftest():
    import contextlib
    import io
    import shutil
    import tempfile

    global DIST
    os.environ.setdefault("GITEE_TOKEN", "selftest-placeholder")
    work = Path(tempfile.mkdtemp(prefix="he_pub_"))
    orig_dist = DIST
    DIST = work / "dist"
    disp, build, _ = load_version()
    cases = 0

    def run_case(label, fake_http, expect_ok=True, expect_in="", fake_run=None, dry=False):
        nonlocal cases
        buf = io.StringIO()
        code = 0
        try:
            with contextlib.redirect_stdout(buf):
                code = flow(Publisher(fake_run or FakeRun(), fake_http), dry, "本次更新要点", disp, build)
        except SystemExit as e:
            code = e.code if isinstance(e.code, int) else 1
        out = buf.getvalue()
        if expect_ok:
            assert code == 0 and ("PUBLISH_OK" in out or "PUBLISH_DRY_OK" in out), label + "\n" + out
        else:
            assert code != 0 and "PUBLISH_FAIL" in out, label + "\n" + out
            assert expect_in in out, label + " 缺少标记 " + expect_in + "\n" + out
        cases += 1
        print("  case", cases, label, "ok")

    # 1 干跑：零写调用
    h1 = FakeHttp()
    run_case("干跑：只跑本地构建与验签，无任何写请求", h1, dry=True)
    assert not any(m in ("POST", "PUT", "DELETE") for m, _ in h1.calls)

    # 2 发布主链路
    h2 = FakeHttp(assets_after_upload=[1])
    run_case("发布主链路：建条目→单包→清单→回读→下载比对→签名核对", h2)
    w = json.loads(h2.written)
    assert w["version"] == disp and w["build"] == build and w["url"].startswith(WHITELIST)
    assert w["sha256"] == hashlib.sha256(b"FAKE-EXE-PAYLOAD").hexdigest()

    # 3 附件数不是 1 → 删条目重建
    h3 = FakeHttp(assets_after_upload=[2, 1])
    run_case("附件数不为 1 时删掉整个条目重建", h3)
    assert any(m == "DELETE" for m, _ in h3.calls)

    # 4 内部号只增不减
    h4 = FakeHttp(manifest={"format": 1, "version": disp, "build": build + 5})
    run_case("发布仓内部号不小于本次则拒绝（不覆盖已发号）", h4, expect_ok=False, expect_in="拒绝覆盖已发号")
    assert not any(m == "POST" for m, _ in h4.calls)

    # 5 验签不通过必须停在发布之前
    h5 = FakeHttp()
    run_case("调试包/未签名包验签不通过即停", h5, expect_ok=False, expect_in="步骤2", fake_run=FakeRun(verify_ok=False))
    assert not any(m in ("POST", "PUT") for m, _ in h5.calls)

    # 6 清单回读不一致
    h6 = FakeHttp(fail_readback=True)
    run_case("清单回读不一致必须失败", h6, expect_ok=False, expect_in="步骤5")

    # 7 下载被换包
    h7 = FakeHttp(bad_download_sha=True)
    run_case("下载包哈希不符必须失败", h7, expect_ok=False, expect_in="步骤6")

    # 8 附件地址不在白名单
    h8 = FakeHttp(bad_url=True)
    run_case("附件地址不在白名单必须拒绝", h8, expect_ok=False, expect_in="步骤3")

    # 9 缺 token 拒绝真发
    saved = os.environ.pop("GITEE_TOKEN", None)
    try:
        with contextlib.redirect_stdout(io.StringIO()):
            code = main(["--publish"])
        assert code != 0
    except SystemExit as e:
        assert e.code != 0
    finally:
        if saved is not None:
            os.environ["GITEE_TOKEN"] = saved
    cases += 1
    print("  case", cases, "缺 GITEE_TOKEN 时真发被拒 ok")

    DIST = orig_dist
    shutil.rmtree(work, ignore_errors=True)
    print("PUBLISH_SELFTEST ok cases={}".format(cases))
    return 0


if __name__ == "__main__":
    sys.exit(main())
